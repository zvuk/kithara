use core::{
    f32::consts::PI,
    iter, mem,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use arrayvec::ArrayVec;
use bon::bon;
use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_config::Config;
use kithara_dsp::{
    delay::DelayLine,
    envelope::{AttackRelease, MinimumWindow, PeakHold, WindowTooLong},
    filter::Fir,
    multiply_in_place,
    param::SmoothedParam64,
    sanitize,
};
use kithara_signal::sanitize_sample;
use num_traits::ToPrimitive;

use super::{Ceiling, CeilingGlide, LimiterControls, LookaheadMs, LowestGain, ReleaseMs};
use crate::consts;

/// Why [`PeakLimiter::new`] built no limiter, or [`PeakLimiter::retune`] kept the old rate.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum LimiterError {
    #[error("limiter carries {channels} channels, more than the {limit} the detector tracks")]
    Channels { channels: usize, limit: usize },
    #[error(
        "a lookahead of {frames} frames at {sample_rate} Hz is longer than the {prepared} frames \
         prepared"
    )]
    Latency {
        sample_rate: NonZeroU32,
        frames: usize,
        prepared: usize,
    },
    #[error(transparent)]
    Pool(#[from] PoolError),
}

/// Output ceiling, gain recovery and lookahead of one [`PeakLimiter`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Config)]
#[config(builder(existing), owner_access, fields(value, get(copy)))]
#[non_exhaustive]
pub struct LimiterConfig {
    /// Linear peak the output never exceeds.
    ceiling: Ceiling,
    /// Milliseconds the gain takes to recover toward unity.
    release_ms: ReleaseMs,
    /// Milliseconds the output trails the input.
    lookahead_ms: LookaheadMs,
}

#[bon]
impl LimiterConfig {
    #[builder(
        builder_type(vis = "pub"),
        start_fn(name = builder, vis = "pub"),
        finish_fn(vis = "pub")
    )]
    fn new(
        #[builder(default)] ceiling: Ceiling,
        #[builder(default)] release_ms: ReleaseMs,
        #[builder(default)] lookahead_ms: LookaheadMs,
    ) -> Self {
        Self {
            ceiling,
            release_ms,
            lookahead_ms,
        }
    }

    /// Whole frames the output trails the input at `sample_rate`: the lookahead rounded to the
    /// nearest frame.
    ///
    /// # Panics
    ///
    /// Never: the longest lookahead at the highest `u32` rate is under 10^8 frames, which fits
    /// `usize` on every target.
    #[must_use]
    pub fn latency_frames(self, sample_rate: NonZeroU32) -> usize {
        let frames = f64::from(f32::from(self.lookahead_ms)) * f64::from(sample_rate.get())
            / f64::from(consts::MS_PER_SEC);
        frames
            .round()
            .to_usize()
            .expect("invariant: 20 ms at u32::MAX Hz is under 10^8 frames, which fits usize")
    }
}

/// Stereo-linked peak limiter: immediate attack, exponential release toward unity, and a unity
/// bypass below the ceiling that is exact for normal finite samples.
///
/// With a lookahead of `L` frames the output trails the input by `L`: each output frame is the
/// input `L` frames earlier under a gain that holds the largest peak of those `L + 1` frames
/// under the ceiling of the output frame, so the gain is down before a peak leaves the delay.
/// A lookahead of zero frames is the same law with no delay.
///
/// The ceiling and an on/off switch move to their targets within 5 ms; the latency stays. Off,
/// the delayed input leaves at unity while the detector, the window and the envelope keep
/// following it, so switching on returns to the limiting gain.
#[derive(Debug, kithara_config::ConfigOwner)]
#[config_owner(config)]
#[non_exhaustive]
pub struct PeakLimiter {
    detector: Fir<
        { Self::DETECTOR_TAPS },
        { 2 * (Self::DETECTOR_PHASES - 1) },
        { Self::DETECTOR_CHANNELS },
        { 2 * Self::DETECTOR_HALF_WIDTH + 1 },
    >,
    config: LimiterConfig,
    envelope: AttackRelease,
    /// Largest peak over the latency and the current frame, negated: the window keeps
    /// the smallest value.
    window: MinimumWindow,
    /// The ceiling over the output frame leaving next.
    glide: CeilingGlide,
    /// The share of the limiting the switch takes away: none on, all off.
    bypass: SmoothedParam64,
    /// The lowest gain applied since the last report, or since the switch last rested off.
    lowest: f32,
    /// Whether the switch rested off since the last report.
    restarted: bool,
    /// Sanitized input on its way to the output; absent when the highest rate has no latency.
    delay: Option<DelayLine>,
    /// Frames the output trails the input at the current rate.
    latency: usize,
    channels: usize,
}

impl PeakLimiter {
    const CHUNK_FRAMES: usize = 256;

    /// Channels the detector keeps history for. The limiter links its channels into one
    /// gain, so a block wider than a small surround layout has no caller here; the extra
    /// channels would silently lose their inter-sample peaks, so `new` rejects them.
    const DETECTOR_CHANNELS: usize = 8;

    /// Half the detector kernel length in input samples. Eight taps per side keep the
    /// reconstruction of a full-scale quarter-rate sinusoid at or above its true peak
    /// while staying within a real-time budget.
    const DETECTOR_HALF_WIDTH: usize = 8;

    /// Oversampling factor of the inter-sample peak detector: the reconstruction is
    /// evaluated at every eighth-sample phase, close enough that a probe never misses
    /// the crest of a partial sitting between two samples.
    const DETECTOR_PHASES: usize = 8;

    /// Storage for the immediate and older seventeen-tap branches.
    const DETECTOR_TAPS: usize = 3 * Self::DETECTOR_HALF_WIDTH + 1;

    /// Build a limiter applying `config` to `channels` linked channels at `sample_rate`, its
    /// latency storage for every rate up to `max_rate` taken from `pools` once.
    ///
    /// # Errors
    /// Returns [`LimiterError::Channels`] when `channels` exceeds what the detector tracks,
    /// [`LimiterError::Pool`] when `pools` cannot hold the latency storage, and
    /// [`LimiterError::Latency`] when the latency at `sample_rate` is longer than at
    /// `max_rate`.
    pub fn new<S>(
        sample_rate: NonZeroU32,
        max_rate: NonZeroU32,
        channels: NonZeroUsize,
        config: LimiterConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, LimiterError>
    where
        S: HasPool<f32>,
    {
        if channels.get() > Self::DETECTOR_CHANNELS {
            return Err(LimiterError::Channels {
                channels: channels.get(),
                limit: Self::DETECTOR_CHANNELS,
            });
        }
        let prepared = config.latency_frames(max_rate);
        let window = MinimumWindow::new(NonZeroUsize::MIN.saturating_add(prepared), pools)?;
        let delay = NonZeroUsize::new(prepared)
            .map(|frames| {
                DelayLine::new(channels, frames.saturating_add(Self::CHUNK_FRAMES), pools)
            })
            .transpose()?;

        let latency = config.latency_frames(sample_rate);
        let taps = Self::detector_taps(latency >= Self::DETECTOR_HALF_WIDTH);

        let mut limiter = Self {
            config,
            detector: Fir::new(taps),
            envelope: Self::release_envelope(config, sample_rate),
            window,
            glide: CeilingGlide::new(config.ceiling, sample_rate),
            bypass: SmoothedParam64::new(0.0, 1.0, consts::LIMITER_TRANSITION, sample_rate),
            lowest: 1.0,
            restarted: false,
            delay,
            latency,
            channels: channels.get(),
        };
        limiter.retune(sample_rate)?;
        Ok(limiter)
    }

    /// Move to `sample_rate` in the storage taken by [`new`](Self::new) and restart from
    /// unity gain and empty history, as a limiter built at that rate, its ceiling and its
    /// switch at their targets; a switch so brought to rest off ends the reported interval.
    ///
    /// # Errors
    /// Returns [`LimiterError::Latency`] when the latency at `sample_rate` is longer than at
    /// the `max_rate` given to [`new`](Self::new); the limiter keeps its rate and state.
    pub fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), LimiterError> {
        let frames = self.config.latency_frames(sample_rate);
        let prepared = self.delay.as_ref().map_or(0, |line| {
            line.capacity().get().saturating_sub(Self::CHUNK_FRAMES)
        });
        if frames > prepared {
            return Err(LimiterError::Latency {
                sample_rate,
                frames,
                prepared,
            });
        }
        self.window
            .set_len(NonZeroUsize::MIN.saturating_add(frames))
            .map_err(|WindowTooLong { capacity, .. }| LimiterError::Latency {
                sample_rate,
                frames,
                prepared: capacity.saturating_sub(1),
            })?;
        if (frames >= Self::DETECTOR_HALF_WIDTH) != (self.latency >= Self::DETECTOR_HALF_WIDTH) {
            self.detector = Fir::new(Self::detector_taps(frames >= Self::DETECTOR_HALF_WIDTH));
        }
        self.latency = frames;
        self.envelope = Self::release_envelope(self.config, sample_rate);
        self.glide.retune(sample_rate);
        self.bypass.update_sample_rate(sample_rate);
        self.finish_controls();
        self.detector.reset();
        if let Some(delay) = self.delay.as_mut() {
            delay.reset();
        }
        Ok(())
    }

    /// Unity gain releasing over `config`'s release time at `sample_rate`.
    fn release_envelope(config: LimiterConfig, sample_rate: NonZeroU32) -> AttackRelease {
        let samples = f32::from(config.release_ms()) / consts::MS_PER_SEC
            * sample_rate.get().to_f32().unwrap_or(1.0);
        AttackRelease::new((-1.0 / samples).exp())
    }

    /// Add past-interval rows without changing the immediate rows or their phase grid.
    fn detector_taps(
        resolved: bool,
    ) -> [[f32; Self::DETECTOR_TAPS]; 2 * (Self::DETECTOR_PHASES - 1)] {
        let phases = Self::DETECTOR_PHASES - 1;
        std::array::from_fn(|phase| {
            std::array::from_fn(|tap| {
                let older = phase >= phases;
                let start = if older { 0 } else { Self::DETECTOR_HALF_WIDTH };
                if (older && !resolved)
                    || !(start..start + 2 * Self::DETECTOR_HALF_WIDTH + 1).contains(&tap)
                {
                    return 0.0;
                }
                let offset = (phase % phases + 1).to_f32().unwrap_or(0.0)
                    / Self::DETECTOR_PHASES.to_f32().unwrap_or(1.0);
                let position = tap.to_f32().unwrap_or(0.0)
                    - (start + Self::DETECTOR_HALF_WIDTH).to_f32().unwrap_or(0.0);
                Self::detector_tap(offset - position)
            })
        })
    }

    /// Hann-windowed sinc evaluated `distance` input samples away from a tap.
    fn detector_tap(distance: f32) -> f32 {
        if distance.abs() < f32::EPSILON {
            return 1.0;
        }
        let argument = PI * distance;
        let half_width = Self::DETECTOR_HALF_WIDTH.to_f32().unwrap_or(1.0);
        let window = 0.5 * (1.0 + (PI * distance / half_width).cos());
        argument.sin() / argument * window
    }

    /// Delay the common prefix by the latency and apply linked gains, without allocation,
    /// setting each of `controls`, in their order, from its frame: the detector sees the
    /// whole block however the controls split it. A control's frame is clamped into the
    /// block: one before the frame of the control ahead of it holds from that frame, and
    /// one at or past the end of the block from the first frame of the next block. An
    /// empty `controls` keeps those in force.
    /// Keep sanitized current and raw future separate until pre-gain history is recorded.
    /// With a lookahead every frame keeps its reconstructed peak, since a ceiling set later
    /// may fall under it before it leaves; without one a block whose reconstruction cannot
    /// reach the lowest ceiling of the block needs none.
    pub fn process_planar<I>(&mut self, channels: &mut [&mut [f32]], controls: I)
    where
        I: IntoIterator<Item = LimiterControls>,
        I::IntoIter: Clone,
    {
        debug_assert_eq!(channels.len(), self.channels);
        debug_assert!(self.channels <= Self::DETECTOR_CHANNELS);
        let frames = channels
            .iter()
            .map(|channel| channel.len())
            .min()
            .unwrap_or(0);
        let controls = controls.into_iter();
        let threshold = if self.latency == 0 {
            controls
                .clone()
                .fold(self.glide.lowest(), |lowest, control| {
                    lowest.min(f32::from(control.ceiling))
                })
        } else {
            f32::NEG_INFINITY
        };
        let mut controls = controls.peekable();
        let reconstruct = self.detector.begin_block(channels, threshold);
        for start in (0..frames).step_by(Self::CHUNK_FRAMES) {
            let end = frames.min(start + Self::CHUNK_FRAMES);
            let count = end - start;
            let mut linked = ArrayVec::<f32, { Self::CHUNK_FRAMES }>::new();
            linked.extend(iter::repeat_n(0.0, count));
            let linked = &mut linked;
            if reconstruct {
                let mut current = ArrayVec::<f32, { Self::CHUNK_FRAMES }>::new();
                let mut peaks = ArrayVec::<f32, { Self::CHUNK_FRAMES }>::new();
                peaks.extend(iter::repeat_n(0.0, count));
                let [current, peaks] = [&mut current, &mut peaks];
                for (index, channel) in channels.iter_mut().enumerate() {
                    current.clear();
                    current.extend(channel[start..end].iter().copied().map(sanitize_sample));
                    let processed = self
                        .detector
                        .process(index, &channel[start..], current, peaks);
                    peaks[processed..].fill(0.0);
                    PeakHold::link(peaks, linked);
                    channel[start..end].copy_from_slice(current);
                }
                for peak in linked.iter_mut() {
                    *peak = -*peak;
                }
            } else {
                for (index, channel) in channels.iter_mut().enumerate() {
                    sanitize(&mut channel[start..end]);
                    self.detector
                        .process(index, &channel[start..], &channel[start..end], linked);
                }
                linked.fill(-0.0);
            }
            self.window.process(linked);
            self.delay(channels, start..end);
            let mut at = start;
            while at < end {
                while let Some(control) = controls.next_if(|control| control.from <= at) {
                    self.control(control);
                }
                let until = controls.peek().map_or(end, |control| control.from.min(end));
                self.limit(channels, at..until, &mut linked[at - start..until - start]);
                at = until;
            }
        }
        controls.for_each(|control| self.control(control));
    }

    /// Set the ceiling and the switch `control` holds.
    fn control(&mut self, control: LimiterControls) {
        self.set_ceiling(control.ceiling);
        self.set_enabled(control.enabled);
    }

    /// Apply to `frames` of every channel the gains that hold the negated window peaks in
    /// `gains` under the ceiling; end the reported interval once the switch rests off.
    fn limit(&mut self, channels: &mut [&mut [f32]], frames: Range<usize>, gains: &mut [f32]) {
        self.targets(gains);
        if self.envelope.gain() == 1.0 && gains.iter().all(|gain| *gain == 1.0) {
            self.pass(gains.len());
        } else {
            self.envelope.process(gains);
            if self.blend(gains) {
                for channel in channels.iter_mut() {
                    multiply_in_place(&mut channel[frames.clone()], gains);
                }
                self.lowest = gains
                    .iter()
                    .fold(self.lowest, |lowest, gain| lowest.min(*gain));
            }
        }
        self.end_interval_if_off();
    }

    /// Bring the ceiling and the switch to their targets.
    fn finish_controls(&mut self) {
        self.glide.finish();
        self.bypass.reset_to_target();
        self.end_interval_if_off();
    }

    /// End the reported interval once the switch rests off.
    fn end_interval_if_off(&mut self) {
        if self.off() {
            self.lowest = 1.0;
            self.restarted = true;
        }
    }

    /// Replace each window's negated largest peak with the gain that holds it under the
    /// ceiling of its output frame.
    fn targets(&mut self, linked: &mut [f32]) {
        let target = |ceiling: f32, peak: f32| {
            if peak > ceiling { ceiling / peak } else { 1.0 }
        };
        if let Some(ceiling) = self.glide.settled() {
            for value in linked {
                *value = target(ceiling, -*value);
            }
        } else {
            for value in linked {
                *value = target(self.glide.step(), -*value);
            }
        }
    }

    /// Move the switch over `frames` frames that reduce nothing.
    fn pass(&mut self, frames: usize) {
        for _ in 0..frames {
            if self.bypass.has_settled() {
                break;
            }
            self.bypass.next_smoothed();
            self.bypass.settle();
        }
    }

    /// Lift each gain toward unity by the share the switch takes away; return whether the
    /// gains still change the output.
    fn blend(&mut self, gains: &mut [f32]) -> bool {
        if self.bypass.has_settled() {
            return !self.off();
        }
        for gain in gains {
            self.bypass.next_smoothed();
            self.bypass.settle();
            let share = self.bypass.current_value().to_f32().unwrap_or(0.0);
            *gain = if share == 1.0 {
                1.0
            } else {
                (1.0 - *gain).mul_add(share, *gain)
            };
        }
        true
    }

    /// Whether the switch rests off.
    fn off(&self) -> bool {
        self.bypass.has_settled() && self.bypass.current_value() == 1.0
    }

    /// Move the ceiling to `ceiling`. Each output frame from the next one processed leaves
    /// under the ceiling of its own frame, which reaches `ceiling` within 5 ms without a
    /// step; the latency stays.
    pub fn set_ceiling(&mut self, ceiling: Ceiling) {
        self.config.ceiling = ceiling;
        self.glide.set(ceiling);
    }

    /// Switch the limiting on or off: the applied gain moves over 5 ms to unity, or back
    /// to the limiting gain; the latency stays.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.bypass.set_value(if enabled { 0.0 } else { 1.0 });
    }

    /// The lowest gain applied since the last call, one when none reduced the output; once
    /// the switch rested off in between, only the gain since. The next call counts from
    /// unity again.
    pub fn take_lowest_gain(&mut self) -> LowestGain {
        let lowest = mem::replace(&mut self.lowest, 1.0);
        if mem::take(&mut self.restarted) {
            LowestGain::Restarted(lowest)
        } else {
            LowestGain::Continued(lowest)
        }
    }

    /// Replace `range` of every channel with the sanitized input the latency earlier.
    fn delay(&mut self, channels: &mut [&mut [f32]], range: Range<usize>) {
        let Some(delay) = self.delay.as_mut().filter(|_| self.latency > 0) else {
            return;
        };
        let reach = self
            .latency
            .saturating_add(range.len())
            .to_f64()
            .unwrap_or(0.0);
        let delayed = delay.write(channels, range.clone()).and_then(|()| {
            let tap = delay.tap(reach)?;
            channels
                .iter_mut()
                .enumerate()
                .try_for_each(|(index, channel)| {
                    delay.read(index, tap, &mut channel[range.clone()])
                })
        });
        debug_assert!(
            delayed.is_ok(),
            "one plane per channel and a chunk beyond the longest latency fit every read"
        );
    }

    /// Reset the gain envelope to unity, forget detector, peak and delayed-input history,
    /// and bring the ceiling and the switch to their targets; a switch so brought to rest
    /// off ends the reported interval.
    pub fn reset(&mut self) {
        self.envelope.reset();
        self.window.reset();
        self.detector.reset();
        if let Some(delay) = self.delay.as_mut() {
            delay.reset();
        }
        self.finish_controls();
    }
}

#[cfg(test)]
mod tests {
    use kithara_fixture_media::reconstruction::reconstructed_peak;
    use kithara_test_fixtures::unit_fixtures::{
        limiter_attack, limiter_half, limiter_infinity, limiter_intersample, limiter_left,
        limiter_negative, limiter_negative_infinity, limiter_peak, limiter_quiet, limiter_recovery,
        limiter_right, limiter_silence, limiter_sine, limiter_smooth, limiter_spike, limiter_two,
    };
    use kithara_test_utils::kithara;

    use super::{super::scalar, *};
    use crate::test_pools::{pools, pools_with_budget};

    fn limiter(sample_rate: u32, release_ms: f32) -> PeakLimiter {
        PeakLimiter::new(
            NonZeroU32::new(sample_rate).unwrap(),
            NonZeroU32::new(sample_rate).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            LimiterConfig::builder()
                .ceiling(Ceiling::try_from(consts::CEILING).unwrap())
                .release_ms(ReleaseMs::try_from(release_ms).unwrap())
                .build(),
            &pools(),
        )
        .unwrap()
    }

    fn run(limiter: &mut PeakLimiter, left: &mut [f32], right: &mut [f32]) {
        let mut chans: [&mut [f32]; 2] = [left, right];
        limiter.process_planar(&mut chans, []);
    }

    fn bits(values: &[f32]) -> Vec<u32> {
        values.iter().copied().map(f32::to_bits).collect()
    }

    #[kithara::test(native)]
    fn bounded_blocks_preserve_pcm_and_following_attack_and_release() {
        let values = [
            0.0_f32,
            -0.0,
            0.02,
            -0.03,
            0.1,
            -0.2,
            0.4,
            -0.1,
            0.98,
            0.98_f32.next_up(),
        ];
        for channel_count in [1, 2, 8] {
            for frames in [0, 1, 7, 17, 127, 255, 256, 257, 600] {
                let mut actual = PeakLimiter::new(
                    NonZeroU32::new(48_000).unwrap(),
                    NonZeroU32::new(48_000).unwrap(),
                    NonZeroUsize::new(channel_count).unwrap(),
                    LimiterConfig::default(),
                    &pools(),
                )
                .unwrap();
                let mut reference = scalar::ScalarLimiter::new(
                    NonZeroU32::new(48_000).unwrap(),
                    NonZeroUsize::new(actual.channels).unwrap(),
                    actual.config,
                )
                .unwrap();
                for (stage, scale) in [0.25, 8.0, 0.25, 1.0, 0.01, 0.99, 2.0, 0.1]
                    .into_iter()
                    .enumerate()
                {
                    let mut channels: Vec<Vec<f32>> = (0..channel_count)
                        .map(|channel| {
                            (0..frames + channel)
                                .map(|frame| {
                                    if stage == 3 && frame == frames / 2 {
                                        [f32::NAN, f32::INFINITY, f32::NEG_INFINITY][channel % 3]
                                    } else {
                                        values[(frame + channel) % values.len()] * scale
                                    }
                                })
                                .collect()
                        })
                        .collect();
                    let mut expected = channels.clone();
                    actual.process_planar(
                        &mut channels
                            .iter_mut()
                            .map(Vec::as_mut_slice)
                            .collect::<Vec<_>>(),
                        [],
                    );
                    reference.process_planar(
                        &mut expected
                            .iter_mut()
                            .map(Vec::as_mut_slice)
                            .collect::<Vec<_>>(),
                    );
                    for (actual, expected) in
                        channels.iter().flatten().zip(expected.iter().flatten())
                    {
                        assert_eq!(actual.to_bits(), expected.to_bits());
                    }
                    assert_eq!(
                        actual.envelope.gain().to_bits(),
                        reference.envelope.to_bits()
                    );
                }
            }
        }
    }

    #[kithara::test(native)]
    fn varying_block_sizes_preserve_history_and_untouched_tails() {
        for channels in [1, 2, 8] {
            let rate = NonZeroU32::new(48_000).unwrap();
            let channels = NonZeroUsize::new(channels).unwrap();
            let config = LimiterConfig::default();
            let mut actual = PeakLimiter::new(rate, rate, channels, config, &pools()).unwrap();
            let mut reference = scalar::ScalarLimiter::new(rate, channels, config).unwrap();
            for (stage, frames) in [600_usize, 1, 0, 7, 257, 1, 256, 0, 255, 7, 600]
                .into_iter()
                .enumerate()
            {
                let mut input: Vec<Vec<f32>> = (0..channels.get())
                    .map(|channel| {
                        (0..frames + channel)
                            .map(|frame| {
                                if stage % 4 == 3 && frame >= frames / 2 {
                                    *[f32::NAN, f32::INFINITY, f32::NEG_INFINITY]
                                        .get(channel % 3)
                                        .unwrap()
                                } else {
                                    let sample = *[0.0, -0.0, 0.125, -0.5, 1.0, -1.0]
                                        .get((frame + channel) % 6)
                                        .unwrap();
                                    sample * if stage % 4 == 0 { 2.0 } else { 0.02 }
                                }
                            })
                            .collect()
                    })
                    .collect();
                let original = input.clone();
                let mut expected = input.clone();
                actual.process_planar(
                    &mut input.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>(),
                    [],
                );
                reference.process_planar(
                    &mut expected
                        .iter_mut()
                        .map(Vec::as_mut_slice)
                        .collect::<Vec<_>>(),
                );
                for ((actual, expected), original) in input.iter().zip(&expected).zip(&original) {
                    assert_eq!(
                        actual
                            .iter()
                            .map(|sample| sample.to_bits())
                            .collect::<Vec<_>>(),
                        expected
                            .iter()
                            .map(|sample| sample.to_bits())
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(
                        actual
                            .get(frames..)
                            .unwrap()
                            .iter()
                            .map(|sample| sample.to_bits())
                            .collect::<Vec<_>>(),
                        original
                            .get(frames..)
                            .unwrap()
                            .iter()
                            .map(|sample| sample.to_bits())
                            .collect::<Vec<_>>()
                    );
                }
                assert_eq!(
                    actual.envelope.gain().to_bits(),
                    reference.envelope.to_bits()
                );
                if stage == 5 {
                    actual.reset();
                    reference.reset();
                }
            }
        }
    }

    #[kithara::test(native)]
    fn an_unprocessed_channel_tail_still_controls_the_detector() {
        for tail in [2.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut actual = limiter(48_000, 50.0);
            let mut reference = scalar::ScalarLimiter::new(
                NonZeroU32::new(48_000).unwrap(),
                NonZeroUsize::new(actual.channels).unwrap(),
                actual.config,
            )
            .unwrap();
            let mut left = [0.1];
            let mut right = [0.1, tail];
            let mut expected_left = left;
            let mut expected_right = right;
            run(&mut actual, &mut left, &mut right);
            reference.process_planar(&mut [&mut expected_left, &mut expected_right]);
            for (actual, expected) in left
                .iter()
                .chain(&right)
                .zip(expected_left.iter().chain(&expected_right))
            {
                assert_eq!(actual.to_bits(), expected.to_bits());
            }
            assert_eq!(
                actual.envelope.gain().to_bits(),
                reference.envelope.to_bits()
            );
        }
    }

    #[kithara::test(native)]
    fn reset_restores_the_scalar_lifecycle() {
        let mut actual = limiter(48_000, 50.0);
        let mut reference = scalar::ScalarLimiter::new(
            NonZeroU32::new(48_000).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            actual.config,
        )
        .unwrap();
        for drive in [2.0, 0.1] {
            let mut input = [[drive; 257]; 2];
            let mut expected = input;
            actual.process_planar(&mut input.each_mut().map(|channel| &mut channel[..]), []);
            reference.process_planar(&mut expected.each_mut().map(|channel| &mut channel[..]));
            assert_eq!(input, expected);
            actual.reset();
            reference.reset();
        }
    }

    #[kithara::test(native)]
    fn inter_sample_peaks_are_held_under_the_ceiling(limiter_intersample: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_intersample.clone();
        let mut right = limiter_intersample.clone();
        let sample_peak = left.iter().fold(0.0_f32, |peak, s| peak.max(s.abs()));
        assert!(
            sample_peak < consts::CEILING,
            "fixture must stay under the ceiling between samples, not at them: {sample_peak}"
        );

        run(&mut lim, &mut left, &mut right);

        let reconstructed = reconstructed_peak(&left);
        assert!(
            reconstructed <= consts::CEILING,
            "reconstructed peak {reconstructed} exceeds ceiling {}",
            consts::CEILING
        );
    }

    #[kithara::test(native)]
    fn more_channels_than_the_detector_tracks_are_rejected() {
        let rate = NonZeroU32::new(44_100).unwrap();
        let wide = NonZeroUsize::new(9).unwrap();
        assert!(matches!(
            PeakLimiter::new(rate, rate, wide, LimiterConfig::default(), &pools()),
            Err(LimiterError::Channels { channels: 9, .. })
        ));
    }

    #[kithara::test]
    fn the_lookahead_history_for_the_highest_rate_is_taken_from_the_region_once() {
        /// 5 ms at 96 kHz trails by 480 frames: one f32 gain target per frame, and each plane
        /// holds those frames and one 256-frame chunk.
        const BYTES: usize = (480 + 2 * (480 + 256)) * size_of::<f32>();
        let rate = NonZeroU32::new(48_000).unwrap();
        let max_rate = NonZeroU32::new(96_000).unwrap();
        let stereo = NonZeroUsize::new(2).unwrap();
        let config = LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).unwrap())
            .build();
        assert!(matches!(
            PeakLimiter::new(
                rate,
                max_rate,
                stereo,
                config,
                &pools_with_budget(BYTES - 1)
            ),
            Err(LimiterError::Pool(PoolError::OverallBudgetExceeded { .. }))
        ));
        let mut limiter =
            PeakLimiter::new(rate, max_rate, stereo, config, &pools_with_budget(BYTES)).unwrap();
        for retuned in [96_000, 44_100, 96_001, 8_000] {
            limiter.retune(NonZeroU32::new(retuned).unwrap()).unwrap();
        }
        let just_above = NonZeroU32::new(96_101).unwrap();
        assert!(matches!(
            limiter.retune(just_above),
            Err(LimiterError::Latency {
                sample_rate,
                frames: 481,
                prepared: 480,
            }) if sample_rate == just_above
        ));
        let above = NonZeroU32::new(192_000).unwrap();
        assert!(matches!(
            limiter.retune(above),
            Err(LimiterError::Latency {
                sample_rate,
                frames: 960,
                prepared: 480,
            }) if sample_rate == above
        ));
        assert!(matches!(
            PeakLimiter::new(above, max_rate, stereo, config, &pools()),
            Err(LimiterError::Latency { frames: 960, .. })
        ));
    }

    #[kithara::test]
    fn a_retuned_limiter_runs_as_one_built_at_the_new_rate() {
        let max_rate = NonZeroU32::new(96_000).unwrap();
        let stereo = NonZeroUsize::new(2).unwrap();
        let config = LimiterConfig::builder()
            .ceiling(Ceiling::try_from(consts::CEILING).unwrap())
            .release_ms(ReleaseMs::try_from(1.0).unwrap())
            .lookahead_ms(LookaheadMs::try_from(5.0).unwrap())
            .build();
        let loud = [1.96_f32; 64];
        let tail: Vec<f32> = (0..200_u16).map(|frame| f32::from(frame) / 256.0).collect();
        let mut retuned = PeakLimiter::new(
            NonZeroU32::new(48_000).unwrap(),
            max_rate,
            stereo,
            config,
            &pools(),
        )
        .unwrap();
        let (mut left, mut right) = (loud, loud);
        run(&mut retuned, &mut left, &mut right);
        assert!(
            retuned.envelope.gain() < 1.0,
            "the overload left the gain down"
        );

        for rate in [44_100, 1_000, 2_000, 44_100] {
            let rate = NonZeroU32::new(rate).unwrap();
            retuned.retune(rate).unwrap();
            let mut fresh = PeakLimiter::new(rate, max_rate, stereo, config, &pools()).unwrap();
            let above = NonZeroU32::new(192_000).unwrap();
            assert!(retuned.retune(above).is_err());
            for block in [&loud[..], &tail[..]] {
                let (mut left, mut right) = (block.to_vec(), block.to_vec());
                let (mut expected_left, mut expected_right) = (block.to_vec(), block.to_vec());
                run(&mut retuned, &mut left, &mut right);
                run(&mut fresh, &mut expected_left, &mut expected_right);
                assert_eq!(bits(&left), bits(&expected_left));
                assert_eq!(bits(&right), bits(&expected_right));
            }
        }
    }

    #[kithara::test(native)]
    fn an_overload_is_cut_to_the_ceiling_and_no_further(limiter_sine: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_sine.clone();
        let mut right = limiter_sine.clone();

        run(&mut lim, &mut left, &mut right);

        // WHY: The detector reconstructs with a shorter kernel than this oracle, so the
        // two disagree at the kernel's own resolution. Measured here at 0.0001 dB, bounded
        // at twice that, three orders below the ceiling's own 0.175 dB of headroom.
        const RESOLUTION_DB: f32 = 0.0002;
        let reconstructed = reconstructed_peak(&left);
        let over_db = 20.0 * (reconstructed / consts::CEILING).log10();
        assert!(
            over_db <= RESOLUTION_DB,
            "reconstructed peak {reconstructed} sits {over_db} dB over ceiling {}",
            consts::CEILING
        );
        let louder: Vec<f32> = left.iter().map(|sample| sample * 1.01).collect();
        let louder = reconstructed_peak(&louder);
        assert!(
            louder > consts::CEILING,
            "one percent of headroom is left unused: {louder}"
        );
    }

    #[kithara::test(native)]
    fn block_length_does_not_change_what_the_detector_sees(limiter_intersample: Vec<f32>) {
        let mut whole = limiter(44_100, 50.0);
        let mut left = limiter_intersample.clone();
        let mut right = limiter_intersample.clone();
        run(&mut whole, &mut left, &mut right);

        let mut split = limiter(44_100, 50.0);
        let mut chopped_l = limiter_intersample.clone();
        let mut chopped_r = limiter_intersample.clone();
        for (block_l, block_r) in chopped_l.chunks_mut(7).zip(chopped_r.chunks_mut(7)) {
            let mut chans: [&mut [f32]; 2] = [block_l, block_r];
            split.process_planar(&mut chans, []);
        }

        // WHY: The last frame of a block judges the interval ahead of it against a held
        // tail, and the samples that actually follow arrive only in the next block, by
        // which time that frame has left. Without lookahead the seam therefore leaks, and
        // the leak is bounded and named rather than hidden: it must stay inside the
        // headroom the ceiling itself reserves, so the seam never reaches full scale.
        const SEAM_LEAK_DB: f32 = 0.1;
        let whole = reconstructed_peak(&left);
        let chopped = reconstructed_peak(&chopped_l);
        assert!(whole <= consts::CEILING, "a single block leaks: {whole}");
        let seam_db = 20.0 * (chopped / consts::CEILING).log10();
        assert!(
            seam_db <= SEAM_LEAK_DB,
            "seven-frame blocks leak {seam_db} dB over the ceiling"
        );
        assert!(chopped < 1.0, "the seam reaches full scale: {chopped}");
    }

    #[kithara::test(native)]
    fn below_ceiling_is_bit_exact_unity(limiter_smooth: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let input = limiter_smooth.clone();
        let mut left = input.clone();
        let mut right = input.clone();
        run(&mut lim, &mut left, &mut right);
        assert_eq!(left, input);
        assert_eq!(right, input);
    }

    #[kithara::test(native)]
    fn positive_peak_clamped_to_ceiling(limiter_peak: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_peak.clone();
        let mut right = limiter_peak.clone();
        run(&mut lim, &mut left, &mut right);
        for &s in &left {
            assert!(s <= consts::CEILING, "sample {s} over ceiling");
            assert!(
                s >= consts::CEILING / consts::STEP_OVERSHOOT - consts::DETECTOR_RESOLUTION,
                "sample {s} ducked deeper than the step out of silence asks"
            );
        }
    }

    #[kithara::test(native)]
    fn negative_peak_clamped_to_ceiling(limiter_negative: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_negative.clone();
        let mut right = limiter_negative.clone();
        run(&mut lim, &mut left, &mut right);
        for &s in &left {
            assert!(s >= -consts::CEILING, "sample {s} under -ceiling");
            assert!(
                s <= -consts::CEILING / consts::STEP_OVERSHOOT + consts::DETECTOR_RESOLUTION,
                "sample {s} ducked deeper than the step out of silence asks"
            );
        }
    }

    #[kithara::test(native)]
    fn no_sample_exceeds_ceiling_over_varied_input(
        limiter_right: Vec<f32>,
        limiter_left: Vec<f32>,
    ) {
        let mut lim = limiter(48_000, 50.0);
        let mut left = limiter_left.clone();
        let mut right = limiter_right.clone();
        {
            let mut chans: [&mut [f32]; 2] = [&mut left, &mut right];
            lim.process_planar(&mut chans, []);
        }
        for (&l, &r) in left.iter().zip(right.iter()) {
            assert!(l.abs() <= consts::CEILING + 1e-6, "left {l} over ceiling");
            assert!(r.abs() <= consts::CEILING + 1e-6, "right {r} over ceiling");
        }
    }

    #[kithara::test(native)]
    fn channels_link_by_frame_peak(limiter_quiet: Vec<f32>, limiter_two: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_two.clone();
        let mut right = limiter_quiet.clone();
        run(&mut lim, &mut left, &mut right);
        let gain = left[0] / 2.0;
        assert!(
            (gain - consts::CEILING / consts::STEP_OVERSHOOT / 2.0).abs()
                < consts::DETECTOR_RESOLUTION,
            "the loud channel did not land a step overshoot under the ceiling: {}",
            left[0]
        );
        assert!(
            0.1f32.mul_add(-gain, right[0]).abs() < 1e-6,
            "the quiet channel took a different gain: {} vs {gain}",
            right[0] / 0.1
        );
    }

    #[kithara::test(native)]
    fn attack_is_immediate_from_first_frame(limiter_attack: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_attack.clone();
        let mut right = limiter_attack.clone();
        run(&mut lim, &mut left, &mut right);
        assert!(
            left[0] <= consts::CEILING,
            "first frame not limited: {}",
            left[0]
        );
        assert!(
            left[0] >= consts::CEILING / consts::STEP_OVERSHOOT - consts::DETECTOR_RESOLUTION,
            "first frame ducked deeper than the step out of silence asks: {}",
            left[0]
        );
    }

    #[kithara::test(native)]
    fn release_recovers_monotonically_toward_unity(
        limiter_half: Vec<f32>,
        limiter_spike: Vec<f32>,
    ) {
        let mut lim = limiter(44_100, 50.0);
        let mut spike_l = limiter_spike.clone();
        let mut spike_r = limiter_spike.clone();
        run(&mut lim, &mut spike_l, &mut spike_r);

        let signal = 0.5_f32;
        let mut prev_gain = 0.0_f32;
        for _ in 0..20_000 {
            let mut l = limiter_half.clone();
            let mut r = limiter_half.clone();
            run(&mut lim, &mut l, &mut r);
            let gain = l[0] / signal;
            assert!(
                gain >= prev_gain - 1e-7,
                "gain went backwards: {prev_gain} -> {gain}"
            );
            assert!(gain <= 1.0 + 1e-7);
            prev_gain = gain;
        }
        assert!(
            prev_gain > 0.99,
            "did not recover toward unity: {prev_gain}"
        );
    }

    #[kithara::test(native)]
    fn release_slope_is_sample_rate_derived(limiter_half: Vec<f32>, limiter_spike: Vec<f32>) {
        let drive = |lim: &mut PeakLimiter| {
            let mut sl = limiter_spike.clone();
            let mut sr = limiter_spike.clone();
            run(lim, &mut sl, &mut sr);
        };
        let recover_after = |lim: &mut PeakLimiter, frames: usize| -> f32 {
            let signal = 0.5_f32;
            let mut gain = 0.0;
            for _ in 0..frames {
                let mut l = limiter_half.clone();
                let mut r = limiter_half.clone();
                run(lim, &mut l, &mut r);
                gain = l[0] / signal;
            }
            gain
        };

        let mut slow = limiter(44_100, 50.0);
        let mut fast = limiter(96_000, 50.0);
        drive(&mut slow);
        drive(&mut fast);
        let g_low = recover_after(&mut slow, 500);
        let g_high = recover_after(&mut fast, 500);
        assert!(
            g_low > g_high,
            "expected slower per-frame recovery at 96k: {g_low} !> {g_high}"
        );
    }

    #[kithara::test(native)]
    fn silence_stays_silent_and_finite(limiter_silence: Vec<f32>) {
        let mut lim = limiter(44_100, 50.0);
        let mut left = limiter_silence.clone();
        let mut right = limiter_silence.clone();
        run(&mut lim, &mut left, &mut right);
        for &s in left.iter().chain(right.iter()) {
            assert_eq!(s, 0.0);
            assert!(s.is_finite());
        }
    }

    #[kithara::test(native)]
    fn non_finite_frame_stays_silent_without_ducking_the_next_block(
        limiter_recovery: Vec<f32>,
        limiter_negative_infinity: Vec<f32>,
        limiter_infinity: Vec<f32>,
    ) {
        let mut lim = limiter(48_000, 50.0);
        let mut spike_l = limiter_infinity.clone();
        let mut spike_r = limiter_negative_infinity.clone();
        run(&mut lim, &mut spike_l, &mut spike_r);
        assert_eq!(spike_l[0], 0.0);
        assert_eq!(spike_r[0], 0.0);

        let signal = 0.5_f32;
        let mut left = limiter_recovery.clone();
        let mut right = limiter_recovery.clone();
        run(&mut lim, &mut left, &mut right);
        assert_eq!(left, [signal; 64], "the block after lost level");
        assert_eq!(right, [signal; 64], "the block after lost level");
    }

    #[kithara::test(native)]
    fn a_configured_ceiling_bounds_the_output(limiter_attack: Vec<f32>) {
        let ceiling = 0.5;
        let mut lim = PeakLimiter::new(
            NonZeroU32::new(44_100).unwrap(),
            NonZeroU32::new(44_100).unwrap(),
            NonZeroUsize::new(2).unwrap(),
            LimiterConfig::builder()
                .ceiling(Ceiling::try_from(ceiling).unwrap())
                .build(),
            &pools(),
        )
        .unwrap();
        let mut left = limiter_attack.clone();
        let mut right = limiter_attack;
        run(&mut lim, &mut left, &mut right);
        assert!(
            left.iter()
                .chain(&right)
                .all(|sample| sample.abs() <= ceiling),
            "every sample must stay under the configured ceiling"
        );
    }
}
