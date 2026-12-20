use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_dsp::{
    fade::FadeCurve,
    filter::{Crossover, FilterError},
    mul_add, multiply_in_place,
    param::{Mix, MixDSP},
};
use kithara_signal::sanitize_sample;
use num_traits::cast::AsPrimitive;

use super::{EqBandConfig, EqConfig, EqError};
use crate::{
    GainDb,
    consts::EQ_BLOCK_FRAMES,
    dsp::{
        filter::{active_band_count, build_crossover, hertz, validate_frequencies},
        gain::{GainBank, GainWrite},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutingOwner {
    Gain(usize),
    Kill,
}

/// Isolator crossover EQ over `CHANNELS` planes that share one band layout, gains and routing.
#[non_exhaustive]
pub struct IsolatorEq<const CHANNELS: usize = 1> {
    filters: Crossover,
    crossover_freqs: SampleBuffer,
    active_bands: usize,
    sample_rate: u32,
    output: [SampleBuffer; CHANNELS],
    band_blocks: [SampleBuffer; CHANNELS],
    gain_blocks: Vec<SampleBuffer>,
    gains: GainBank,
    bypass: MixDSP,
    silence: MixDSP,
    bypass_owner: Option<RoutingOwner>,
    silence_owner: Option<RoutingOwner>,
}

impl<const CHANNELS: usize> IsolatorEq<CHANNELS> {
    /// Build an isolator over `bands`.
    ///
    /// # Errors
    ///
    /// Returns [`EqError`] when the crossover design is invalid or the region
    /// cannot hand out the filter states and gain bank this isolator runs on.
    pub fn new<S>(
        config: &EqConfig<S>,
        bands: &[EqBandConfig],
        sample_rate: u32,
    ) -> Result<Self, EqError>
    where
        S: HasPool<f32>,
    {
        validate_frequencies(bands.iter().map(EqBandConfig::frequency))?;
        let channels = NonZeroUsize::new(CHANNELS).ok_or(FilterError::Shape)?;
        let rate = NonZeroU32::new(sample_rate).unwrap_or(NonZeroU32::MIN);
        let bypass = if bands.iter().all(|band| band.gain_db() == GainDb::default()) {
            Mix::FULLY_DRY
        } else {
            Mix::FULLY_WET
        };
        let silence = if !bands.is_empty() && bands.iter().all(|band| band.gain_db() == GainDb::MIN)
        {
            Mix::FULLY_DRY
        } else {
            Mix::FULLY_WET
        };
        let sample_rate: f32 = sample_rate.as_();
        let crossover_count = bands.len().saturating_sub(1);
        let mut crossover_freqs = config.pools().get_with_len::<f32>(crossover_count)?;
        for (frequency, pair) in crossover_freqs.iter_mut().zip(bands.windows(2)) {
            *frequency = (pair[0].frequency() * pair[1].frequency()).sqrt();
        }
        let (filters, active_bands) = build_crossover(channels, &crossover_freqs, rate.get())?;
        let band_len = bands.len().saturating_mul(EQ_BLOCK_FRAMES);
        Ok(Self {
            bypass: MixDSP::new(bypass, FadeCurve::Linear, config.smoothing(), rate),
            silence: MixDSP::new(silence, FadeCurve::Linear, config.smoothing(), rate),
            bypass_owner: None,
            silence_owner: None,
            filters,
            crossover_freqs,
            active_bands,
            sample_rate: rate.get(),
            output: channel_planes(config, EQ_BLOCK_FRAMES)?,
            band_blocks: channel_planes(config, band_len)?,
            gain_blocks: (0..bands.len())
                .map(|_| config.pools().get_with_len::<f32>(EQ_BLOCK_FRAMES))
                .collect::<Result<_, _>>()?,
            gains: GainBank::new(
                bands.iter().map(EqBandConfig::gain_db),
                sample_rate,
                config.smoothing(),
            ),
        })
    }

    fn apply_routing(&mut self, input: &[&[f32]; CHANNELS], frames: usize) {
        if self.bypass.has_settled() && self.silence.has_settled() {
            if self.silence.first_gain_target() >= 0.99999 {
                for plane in &mut self.output {
                    plane[..frames].fill(0.0);
                }
                return;
            }
            if self.silence.second_gain_target() >= 0.99999 {
                if self.bypass.first_gain_target() >= 0.99999 {
                    for (plane, dry) in self.output.iter_mut().zip(input) {
                        let dst = &mut plane[..frames];
                        dst.copy_from_slice(&dry[..frames]);
                        kithara_dsp::sanitize(dst);
                    }
                    return;
                }
                if self.bypass.second_gain_target() >= 0.99999 {
                    for plane in &mut self.output {
                        kithara_dsp::sanitize(&mut plane[..frames]);
                    }
                    return;
                }
            }
        }
        let mut scratch = [[0.0_f32]; 2];
        for frame in 0..frames {
            let dry = input.map(|plane| [sanitize_sample(plane[frame])]);
            let mut wet = self
                .output
                .each_ref()
                .map(|plane| [sanitize_sample(plane[frame])]);
            let [first, second] = &mut scratch;
            self.bypass
                .mix_dry_into_wet(&dry, &mut wet, 0..1, 0..1, first, second);
            self.silence.mix_dry_into_wet(
                &[[0.0_f32]; CHANNELS],
                &mut wet,
                0..1,
                0..1,
                first,
                second,
            );
            for (plane, [wet]) in self.output.iter_mut().zip(wet) {
                plane[frame] = sanitize_sample(wet);
            }
        }
    }

    pub(super) fn clear_kills(&mut self) {
        if self.gains.clear_kills() {
            self.bypass_owner = None;
            self.silence_owner = None;
            self.update_mix(None);
            self.bypass.reset_to_target();
            self.silence.reset_to_target();
        }
    }

    fn is_settled_dry(&self) -> bool {
        self.bypass.has_settled()
            && self.silence.has_settled()
            && self.silence.second_gain_target() >= 0.99999
            && self.bypass.first_gain_target() >= 0.99999
    }

    /// Runs the common prefix of the channel planes, at most one EQ block, and returns it.
    pub(super) fn process_block(&mut self, input: [&[f32]; CHANNELS]) -> [&mut [f32]; CHANNELS] {
        let frames = input
            .iter()
            .map(|plane| plane.len())
            .fold(EQ_BLOCK_FRAMES, usize::min);
        if frames == 0 {
            return self.output.each_mut().map(|plane| &mut plane[..0]);
        }
        for (output, input) in self.output.iter_mut().zip(&input) {
            let dst = &mut output[..frames];
            dst.copy_from_slice(&input[..frames]);
            kithara_dsp::sanitize(dst);
        }
        self.gains.fill(&mut self.gain_blocks, frames);
        let dry = self.is_settled_dry();
        match self.active_bands.min(self.gains.len()) {
            0 => {}
            1 => {
                if !dry {
                    for output in &mut self.output {
                        multiply_in_place(&mut output[..frames], &self.gain_blocks[0][..frames]);
                    }
                }
            }
            active => {
                let band_len = active.saturating_mul(frames);
                {
                    let input_planes = self.output.each_ref().map(|plane| &plane[..frames]);
                    let mut band_planes = self
                        .band_blocks
                        .each_mut()
                        .map(|plane| &mut plane[..band_len]);
                    self.filters.split(&input_planes, &mut band_planes);
                }
                if !dry {
                    for (output, band_plane) in self.output.iter_mut().zip(&self.band_blocks) {
                        let output = &mut output[..frames];
                        output.fill(0.0);
                        for (band, gain) in band_plane[..band_len]
                            .chunks_exact(frames)
                            .zip(&self.gain_blocks)
                        {
                            mul_add(band, &gain[..frames], output);
                        }
                    }
                }
            }
        }
        if !dry {
            self.apply_routing(&input, frames);
        }
        self.output.each_mut().map(|plane| &mut plane[..frames])
    }

    /// Runs one frame of every channel.
    #[inline]
    pub fn process_frame(&mut self, input: [f32; CHANNELS]) -> [f32; CHANNELS] {
        self.process_block(input.each_ref().map(std::slice::from_ref))
            .map(|output| output[0])
    }

    pub fn reset(&mut self) {
        self.gains.reset();
        self.reset_history();
    }

    fn reset_history(&mut self) {
        self.filters.reset();
        self.bypass_owner = None;
        self.silence_owner = None;
        self.update_mix(None);
        self.bypass.reset_to_target();
        self.silence.reset_to_target();
    }

    pub(crate) fn set_explicit(&mut self, band: usize, gain_db: GainDb) {
        let owner = Some(RoutingOwner::Gain(band));
        let changed = match self.gains.set_explicit(band, gain_db) {
            GainWrite::Unchanged => false,
            GainWrite::Applied => {
                self.update_mix(owner);
                true
            }
            GainWrite::Gliding => {
                self.update_mix(Some(RoutingOwner::Kill));
                return;
            }
            GainWrite::Masked => return,
        };
        if (changed || self.bypass_owner == owner) && self.bypass_owner != Some(RoutingOwner::Kill)
        {
            self.bypass.reset_to_target();
            self.bypass_owner = None;
        }
        if (changed || self.silence_owner == owner)
            && self.silence_owner != Some(RoutingOwner::Kill)
        {
            self.silence.reset_to_target();
            self.silence_owner = None;
        }
    }

    pub fn set_gain(&mut self, band: usize, gain_db: GainDb) {
        self.gains.set(band, gain_db);
        self.update_mix(Some(RoutingOwner::Gain(band)));
    }

    pub(super) fn set_kill(&mut self, band: usize, on: bool) {
        if self.gains.set_kill(band, on) {
            self.update_mix(Some(RoutingOwner::Kill));
        }
    }

    fn update_mix(&mut self, owner: Option<RoutingOwner>) {
        let (bypass, silence) = self.gains.bypass_and_silence();
        update_route(&mut self.bypass, &mut self.bypass_owner, bypass, owner);
        update_route(&mut self.silence, &mut self.silence_owner, silence, owner);
    }

    /// Retunes the crossover and smoothers, clearing filter history.
    ///
    /// # Panics
    /// Panics if the before validated crossover cannot be retuned.
    pub fn update_sample_rate(&mut self, sample_rate: u32) {
        let rate = NonZeroU32::new(sample_rate).unwrap_or(NonZeroU32::MIN);
        if self.sample_rate == rate.get() {
            return;
        }
        self.bypass.update_sample_rate(rate);
        self.silence.update_sample_rate(rate);
        let sample_rate = sample_rate.as_();
        self.gains.update_sample_rate(sample_rate);
        let active_bands = active_band_count(&self.crossover_freqs, rate.get());
        if self.active_bands == active_bands {
            self.filters
                .update_sample_rate(hertz(f64::from(rate.get())))
                .unwrap_or_else(|error| panic!("validated EQ sample-rate retune: {error}"));
        } else {
            let channels =
                NonZeroUsize::new(CHANNELS).expect("validated EQ channel count is non-zero");
            (self.filters, self.active_bands) =
                build_crossover(channels, &self.crossover_freqs, rate.get())
                    .unwrap_or_else(|error| panic!("validated EQ crossover rebuild: {error}"));
        }
        self.sample_rate = rate.get();
    }

    delegate::delegate! {
        to self.gains {
            #[must_use]
            #[call(len)]
            pub const fn band_count(&self) -> usize;
            #[must_use]
            #[call(target)]
            pub fn target_gain(&self, band: usize) -> Option<GainDb>;
            pub(super) fn killed(&self, band: usize) -> Option<bool>;
        }
    }
}

/// One pooled EQ plane per channel with `len` samples.
fn channel_planes<S, const CHANNELS: usize>(
    config: &EqConfig<S>,
    len: usize,
) -> Result<[SampleBuffer; CHANNELS], EqError>
where
    S: HasPool<f32>,
{
    let planes: Vec<_> = (0..CHANNELS)
        .map(|_| config.pools().get_with_len::<f32>(len))
        .collect::<Result<_, _>>()?;
    Ok(planes
        .try_into()
        .unwrap_or_else(|_| unreachable!("one plane is taken per channel")))
}

fn update_route(
    mix: &mut MixDSP,
    owner: &mut Option<RoutingOwner>,
    dry: bool,
    change: Option<RoutingOwner>,
) {
    let target = if dry { Mix::FULLY_DRY } else { Mix::FULLY_WET };
    if mix.second_gain_target() != target.get()
        && (*owner != Some(RoutingOwner::Kill) || mix.has_settled())
    {
        *owner = change;
    }
    mix.set_mix(target, FadeCurve::Linear);
}

#[cfg(test)]
mod tests {
    use kithara_dsp::param::SmoothingFilterCoeff;
    use kithara_test_fixtures::{portable, unit_fixtures::eq_impulse};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{pools, pools_with_budget};

    #[kithara::test]
    fn eq_kill_settled_release_preserves_program_takeover_during_a_manual_ramp() {
        let config = EqConfig::builder(pools()).build();
        let initial = GainDb::checked(-6.0).expect("initial gain");
        let band = EqBandConfig::builder().gain_db(initial).build();
        let mut released = IsolatorEq::new(&config, &[band], 48_000).expect("released band");
        let mut reference = IsolatorEq::new(&config, &[band], 48_000).expect("reference band");
        released.set_kill(0, true);
        for _ in 0..48_000 {
            released.process_frame([0.25]);
        }
        assert_eq!(released.process_frame([0.25])[0].to_bits(), 0);
        released.set_kill(0, false);
        for _ in 0..48_000 {
            released.process_frame([0.25]);
            reference.process_frame([0.25]);
        }
        let settled = (0.25 * initial.linear()).to_bits();
        assert_eq!(released.process_frame([0.25])[0].to_bits(), settled);
        assert_eq!(reference.process_frame([0.25])[0].to_bits(), settled);

        let manual = GainDb::checked(6.0).expect("manual gain");
        released.set_gain(0, manual);
        reference.set_gain(0, manual);
        for _ in 0..32 {
            let expected = reference.process_frame([0.25])[0].to_bits();
            assert_ne!(expected, (0.25 * manual.linear()).to_bits());
            assert_eq!(released.process_frame([0.25])[0].to_bits(), expected);
        }

        released.set_explicit(0, GainDb::DEFAULT);
        reference.set_explicit(0, GainDb::DEFAULT);
        let expected = reference.process_frame([0.25])[0].to_bits();
        assert_eq!(expected, 0.25_f32.to_bits());
        assert_eq!(
            released.process_frame([0.25])[0].to_bits(),
            expected,
            "program takeover frame"
        );
    }

    #[kithara::test]
    #[case::bypass(GainDb::DEFAULT, GainDb::MAX)]
    #[case::silence(GainDb::MIN, GainDb::DEFAULT)]
    fn eq_kill_routing_transition_is_not_snapped_by_another_band_program(
        #[case] initial: GainDb,
        #[case] program: GainDb,
    ) {
        let mut bands = super::super::band::generate_log_spaced_bands(2);
        bands[1].set_gain_db(initial);
        let config = EqConfig::builder(pools()).build();
        let mut eq = IsolatorEq::new(&config, &bands, 48_000).expect("isolator");
        let settled = |eq: &IsolatorEq| {
            if initial == GainDb::MIN {
                eq.silence.has_settled()
            } else {
                eq.bypass.has_settled()
            }
        };
        assert!(settled(&eq));
        eq.set_kill(0, true);
        for _ in 0..128 {
            assert!(eq.process_frame([0.25])[0].is_finite());
        }
        assert!(!settled(&eq));
        eq.set_explicit(1, program);
        assert!(!settled(&eq));
        assert!(eq.process_frame([0.25])[0].is_finite());
    }

    #[kithara::test]
    #[case::slow(16_000, 1.0, true)]
    #[case::steep(4_000, 12.0, false)]
    fn eq_kill_off_regains_exact_program_tracking_after_the_smoother_settles(
        #[case] frames: u16,
        #[case] span: f32,
        #[case] settles_while_running: bool,
    ) {
        let initial = GainDb::checked(-6.0).expect("initial gain");
        let config = EqConfig::builder(pools()).build();
        let band = EqBandConfig::builder().gain_db(initial).build();
        let mut eq = IsolatorEq::new(&config, &[band], 48_000).expect("isolator");
        eq.set_kill(0, true);
        for _ in 0..48_000 {
            eq.process_frame([0.25]);
        }
        assert_eq!(eq.process_frame([0.25])[0].to_bits(), 0);
        eq.set_kill(0, false);
        let mut tracked = false;
        for frame in 0..frames {
            let gain = GainDb::checked(-6.0 + span * f32::from(frame) / f32::from(frames))
                .expect("program gain");
            eq.set_explicit(0, gain);
            let pcm = eq.process_frame([0.25])[0];
            let expected = 0.25 * gain.linear();
            assert!(pcm.is_finite());
            assert_eq!(eq.target_gain(0), Some(gain));
            let exact = pcm.to_bits() == expected.to_bits();
            if frame == 0 {
                assert!(pcm > 0.0 && pcm < expected);
            }
            assert!(!tracked || exact);
            tracked |= exact;
        }
        assert_eq!(tracked, settles_while_running);
        let held = GainDb::checked(-6.0 + span).expect("held gain");
        for _ in 0..48_000 {
            eq.set_explicit(0, held);
            eq.process_frame([0.25]);
        }
        assert_eq!(
            eq.process_frame([0.25])[0].to_bits(),
            (0.25 * held.linear()).to_bits()
        );
        eq.set_explicit(0, initial);
        assert_eq!(
            eq.process_frame([0.25])[0].to_bits(),
            (0.25 * initial.linear()).to_bits()
        );
    }

    #[kithara::test]
    fn a_decaying_tail_never_leaks_denormals(eq_impulse: Vec<f32>) {
        const SAMPLE_RATE: u32 = 48_000;

        let bands = super::super::band::generate_log_spaced_bands(3);
        let config = EqConfig::builder(pools()).build();
        let mut eq = IsolatorEq::new(&config, &bands, SAMPLE_RATE)
            .unwrap_or_else(|error| panic!("test isolator: {error}"));
        for band in 0..bands.len() {
            eq.set_gain(band, GainDb::MAX);
        }

        let _ = eq.process_frame([eq_impulse[0]])[0];
        let denormals = eq_impulse[1..]
            .iter()
            .copied()
            .map(|sample| eq.process_frame([sample])[0])
            .filter(|out| *out != 0.0 && out.abs() < f32::MIN_POSITIVE)
            .count();

        assert_eq!(denormals, 0, "impulse tail leaked {denormals} denormals");
    }

    /// Gain moves from unity ramp at sample rate. Output steps never exceed
    /// tone slope plus the smoother's per-sample share. That share is the
    /// smoothing filter's first step over the whole gain range.
    #[kithara::test]
    fn a_gain_move_from_unity_never_steps() {
        const SAMPLE_RATE: u32 = 48_000;
        const TONE_HZ: f32 = 440.0;
        const CHANGE_AT: usize = 480;
        let bands = super::super::band::generate_log_spaced_bands(3);
        let config = EqConfig::builder(pools()).build();
        let mut eq = IsolatorEq::new(&config, &bands, SAMPLE_RATE)
            .unwrap_or_else(|error| panic!("test isolator: {error}"));
        let rate: f32 = SAMPLE_RATE.as_();
        let tone = portable::eq_sine_440();
        let mut previous = eq.process_frame([tone[0]])[0];
        let mut max_step = 0.0_f32;
        for (n, sample) in tone.iter().enumerate().skip(1) {
            if n == CHANGE_AT {
                eq.set_gain(1, GainDb::MIN);
            }
            let out = eq.process_frame([*sample])[0];
            if n >= CHANGE_AT / 2 {
                max_step = max_step.max((out - previous).abs());
            }
            previous = out;
        }
        let slope = TONE_HZ * std::f32::consts::TAU / rate;
        let smoothing = config.smoothing();
        let rate = NonZeroU32::new(SAMPLE_RATE).expect("static sample rate is non-zero");
        let coeff =
            SmoothingFilterCoeff::new(rate, smoothing.smooth_seconds, smoothing.settle_ratio);
        let ramp = coeff.a0;
        assert!(
            max_step <= slope + ramp,
            "a gain move stepped the output: {max_step} > {slope} + {ramp}"
        );
    }

    #[kithara::test]
    fn bands_above_nyquist_are_empty_instead_of_duplicating_the_input() {
        let config = EqConfig::builder(pools()).build();
        let mut bands = super::super::band::generate_log_spaced_bands(2);
        bands[1].set_gain_db(GainDb::MAX);
        let mut eq = IsolatorEq::new(&config, &bands, 1_000).expect("low-rate isolator");

        for input in [0.25, -0.5, 1.0] {
            assert_eq!(eq.process_frame([input])[0].to_bits(), input.to_bits());
        }
    }

    #[kithara::test]
    fn retune_drops_and_restores_bands_at_nyquist() {
        let config = EqConfig::builder(pools()).build();
        let mut bands = super::super::band::generate_log_spaced_bands(3);
        bands[1].set_gain_db(GainDb::checked(-6.0).expect("middle gain"));
        bands[2].set_gain_db(GainDb::MAX);
        let mut retuned = IsolatorEq::new(&config, &bands, 48_000).expect("initial isolator");
        for sample in [0.25, -0.5, 0.75, -1.0] {
            retuned.process_frame([sample]);
        }

        retuned.update_sample_rate(2_000);
        let mut fresh = IsolatorEq::new(&config, &bands, 2_000).expect("low-rate isolator");
        for frame in 0..257 {
            let input = f32::from(u16::try_from(frame % 31).expect("bounded input")) / 31.0 - 0.5;
            assert_eq!(
                retuned.process_frame([input])[0].to_bits(),
                fresh.process_frame([input])[0].to_bits()
            );
        }

        let mut other_high_gain = bands.clone();
        other_high_gain[2].set_gain_db(GainDb::MIN);
        let mut silent_high = IsolatorEq::new(&config, &other_high_gain, 2_000).expect("low rate");
        let mut boosted_high = IsolatorEq::new(&config, &bands, 2_000).expect("low rate");
        for input in [0.25, -0.5, 0.75, -1.0] {
            assert_eq!(
                silent_high.process_frame([input])[0].to_bits(),
                boosted_high.process_frame([input])[0].to_bits()
            );
        }

        retuned.update_sample_rate(48_000);
        let mut restored = IsolatorEq::new(&config, &bands, 48_000).expect("restored isolator");
        for input in [0.25, -0.5, 0.75, -1.0] {
            assert_eq!(
                retuned.process_frame([input])[0].to_bits(),
                restored.process_frame([input])[0].to_bits()
            );
        }
    }

    #[kithara::test]
    fn reusable_storage_returns_to_the_injected_pool() {
        let pools = pools_with_budget(1024 * 1024);
        let bands = super::super::band::generate_log_spaced_bands(3);
        let config = EqConfig::builder(pools.clone()).build();

        let first = IsolatorEq::<1>::new(&config, &bands, 48_000)
            .unwrap_or_else(|error| panic!("first isolator: {error}"));
        drop(first);
        let allocated = pools.stats().allocated_bytes;

        let _second = IsolatorEq::<1>::new(&config, &bands, 48_000)
            .unwrap_or_else(|error| panic!("second isolator: {error}"));

        assert_eq!(pools.stats().allocated_bytes, allocated);
    }
}
