use std::{
    f64::consts::{FRAC_1_SQRT_2, PI},
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{
    StatefulSample,
    filter::{FilterError, StatefulError, SvfDesign},
    param::{SmoothedParam64, SmootherConfig},
};
use num_traits::ToPrimitive;

use super::{EqBandConfig, EqConfig, EqError};
use crate::{
    GainDb,
    consts::{ISOLATOR_ALLPASS_GAIN, ISOLATOR_CROSSOVER_STAGES, NYQUIST_RATIO, STEREO},
    dsp::{
        filter::{Section, validate_frequencies},
        scale_progress,
    },
};

type BandSplit<H> = ([H; 2], [H; 2]);

struct Split<T: StatefulSample> {
    stages: [Section<T, 2>; ISOLATOR_CROSSOVER_STAGES * 2],
    allpass: Box<[Section<T, 2>]>,
}

impl<T: StatefulSample> Split<T> {
    fn reset(&mut self) {
        for s in self.stages.iter_mut().chain(&mut self.allpass) {
            s.reset();
        }
    }

    fn split_band(
        &mut self,
        mut rem: [T::History; 2],
        allpass_count: usize,
    ) -> Result<BandSplit<T::History>, StatefulError>
    where
        T::History: PartialEq + ToPrimitive,
    {
        let (low, high) = self.stages.split_at_mut(ISOLATOR_CROSSOVER_STAGES);
        let mut band = rem;
        for s in low {
            band = s.frame(band)?;
        }
        for s in high {
            rem = s.frame(rem)?;
        }
        for s in self.allpass.iter_mut().take(allpass_count) {
            band = s.frame(band)?;
        }
        Ok((band, rem))
    }
}

struct BandGain {
    target: GainDb,
    killed: bool,
    smoother: SmoothedParam64,
}

fn step_smoother(s: &mut SmoothedParam64) -> f64 {
    if !s.has_settled() {
        s.next_smoothed();
        s.settle();
    }
    s.current_value()
}

impl BandGain {
    fn set_kill(&mut self, on: bool) {
        self.killed = on;
        let g = f64::from(self.target.linear());
        self.smoother.set_value(if on { 0.0 } else { g });
    }
}

/// Stereo LR4 crossover isolator operating directly on unpacked `T::History` planes.
#[non_exhaustive]
pub struct TypedIsolatorEq<T: StatefulSample> {
    crossovers: Box<[f64]>,
    splits: Box<[Split<T>]>,
    gains: Box<[BandGain]>,
    bypass: SmoothedParam64,
    active_splits: usize,
    rate: NonZeroU32,
}

impl<T: StatefulSample> TypedIsolatorEq<T>
where
    T::History: PartialEq + ToPrimitive,
{
    /// Builds a typed stereo isolator for `bands` at `rate`.
    /// # Errors
    /// Returns [`EqError`] when frequencies are invalid or non-finite.
    pub fn try_new<S>(
        config: &EqConfig<S>,
        bands: &[EqBandConfig],
        rate: NonZeroU32,
    ) -> Result<Self, EqError> {
        validate_frequencies(bands.iter().map(EqBandConfig::frequency))?;
        let crossovers: Box<[f64]> = bands
            .windows(2)
            .map(|p| {
                let f = (f64::from(p[0].frequency()) * f64::from(p[1].frequency())).sqrt();
                (f.is_finite() && f > 0.0)
                    .then_some(f)
                    .ok_or(FilterError::Parameters)
            })
            .collect::<Result<_, _>>()?;
        let n = crossovers.len();
        let uncfg = |_| Section::unconfigured();
        let splits = (0..n)
            .map(|i| Split {
                stages: std::array::from_fn(uncfg),
                allpass: (0..n.saturating_sub(i + 1)).map(uncfg).collect(),
            })
            .collect();
        let (sm, span) = (config.smoothing(), f64::from(GainDb::MAX.linear()));
        let gains = bands
            .iter()
            .map(|b| BandGain {
                target: b.gain_db(),
                killed: false,
                smoother: SmoothedParam64::new(f64::from(b.gain_db().linear()), span, sm, rate),
            })
            .collect();
        let init = f64::from(bands.iter().any(|b| b.gain_db() != GainDb::DEFAULT));
        let mut iso = Self {
            crossovers,
            splits,
            gains,
            bypass: SmoothedParam64::new(init, 1.0, sm, rate),
            active_splits: 0,
            rate,
        };
        iso.tune_splits(rate);
        Ok(iso)
    }

    fn tune_splits(&mut self, rate: NonZeroU32) {
        let nyquist = f64::from(rate.get()) * NYQUIST_RATIO;
        let active = self.crossovers.iter().take_while(|&&f| f < nyquist).count();
        self.active_splits = active;
        let k = FRAC_1_SQRT_2.recip();
        let warp = |f: f64| (PI * f.min(SvfDesign::max_cutoff(rate)) / f64::from(rate.get())).tan();
        let freqs = &self.crossovers[..active];
        for (i, (split, &freq)) in self.splits.iter_mut().zip(freqs).enumerate() {
            let (low, high) = split.stages.split_at_mut(ISOLATOR_CROSSOVER_STAGES);
            let g = warp(freq);
            for s in low {
                s.tune(g, k, [0.0, 0.0, 1.0]);
            }
            for s in high {
                s.tune(g, k, [1.0, -k, -1.0]);
            }
            for (s, &next) in split.allpass.iter_mut().zip(&freqs[i + 1..]) {
                s.tune(warp(next), k, [1.0, ISOLATOR_ALLPASS_GAIN * k, 0.0]);
            }
            split.reset();
        }
        if let Some(rest) = self.splits.get_mut(active..) {
            rest.iter_mut().for_each(Split::reset);
        }
    }

    /// Number of prepared bands.
    #[must_use]
    pub const fn band_count(&self) -> usize {
        self.gains.len()
    }

    fn sync_bypass(&mut self) {
        let active = self
            .gains
            .iter()
            .any(|g| g.killed || g.target != GainDb::DEFAULT);
        self.bypass.set_value(f64::from(active));
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if self.rate == rate {
            return;
        }
        self.rate = rate;
        self.bypass.update_sample_rate(rate);
        self.gains
            .iter_mut()
            .for_each(|g| g.smoother.update_sample_rate(rate));
        self.tune_splits(rate);
    }

    fn is_tail_exhausted(&self) -> bool {
        let rest = |s: &Split<T>| s.stages.iter().chain(&s.allpass).all(Section::is_reset);
        self.bypass.has_settled()
            && self.gains.iter().all(|g| g.smoother.has_settled())
            && self.splits.iter().all(rest)
    }

    fn frame_or_reset(&mut self, dry: [T::History; 2]) -> [T::History; 2] {
        self.step_frame(dry).unwrap_or_else(|_| {
            self.splits.iter_mut().for_each(Split::reset);
            [T::ZERO; STEREO.get()]
        })
    }

    fn settled_shortcut(&mut self, x: [T::History; 2], mix: f64) -> Option<[T::History; 2]> {
        let settled = self.gains.iter().all(|g| g.smoother.has_settled());
        if self.bypass.has_settled() && settled {
            if mix == 0.0 {
                self.splits.iter_mut().for_each(Split::reset);
                return Some(x);
            }
            let killed = !self.gains.is_empty()
                && self
                    .gains
                    .iter()
                    .all(|g| g.killed || g.target == GainDb::MIN);
            if mix == 1.0 && killed {
                self.splits.iter_mut().for_each(Split::reset);
                return Some([T::ZERO; STEREO.get()]);
            }
        }
        None
    }

    fn step_frame(&mut self, input: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        let wet_mix = step_smoother(&mut self.bypass);
        if let Some(shortcut) = self.settled_shortcut(input, wet_mix) {
            return Ok(shortcut);
        }
        let (unity, active) = (T::coefficient(1.0)?, self.active_splits);
        let (mut rem, mut sum) = (input, [T::ZERO; STEREO.get()]);
        for (i, split) in self.splits.iter_mut().take(active).enumerate() {
            let (band, next) = split.split_band(rem, active.saturating_sub(i + 1))?;
            rem = next;
            let g = step_smoother(&mut self.gains[i].smoother);
            add_weighted::<T>(&mut sum, band, g, unity)?;
        }
        if let Some(last) = self.gains.get_mut(active) {
            let gain = step_smoother(&mut last.smoother);
            if gain == 1.0 && active == 0 {
                sum = rem;
            } else {
                add_weighted::<T>(&mut sum, rem, gain, unity)?;
            }
        }
        let rest = self.gains.get_mut(active.saturating_add(1)..);
        for g in rest.into_iter().flatten() {
            let _ = step_smoother(&mut g.smoother);
        }
        if wet_mix < 1.0 {
            return Ok([
                T::lerp(input[0], sum[0], wet_mix)?,
                T::lerp(input[1], sum[1], wet_mix)?,
            ]);
        }
        Ok(sum)
    }
}

fn add_weighted<T: StatefulSample>(
    sum: &mut [T::History; 2],
    x: [T::History; 2],
    gain: f64,
    unity: T::History,
) -> Result<(), StatefulError> {
    if gain != 0.0 {
        let coeff = T::coefficient(gain)?;
        for (out, &sample) in sum.iter_mut().zip(&x) {
            *out = T::weighted(&[*out, sample], &[unity, coeff])?;
        }
    }
    Ok(())
}

fn fade_steps(rate: NonZeroU32, smoothing: SmootherConfig) -> usize {
    let secs = f64::from(smoothing.smooth_seconds.max(0.0));
    let n = (f64::from(rate.get()) * secs).ceil();
    n.to_usize().unwrap_or(1).max(1)
}

/// Stereo equalizer that crossfades typed layouts on unpacked `T::History` planes.
#[non_exhaustive]
pub struct TypedStereoEq<T: StatefulSample> {
    active: Option<Box<TypedIsolatorEq<T>>>,
    retiring: Option<Box<TypedIsolatorEq<T>>>,
    pending: Option<Box<TypedIsolatorEq<T>>>,
    retired: Option<Box<TypedIsolatorEq<T>>>,
    smoothing: SmootherConfig,
    sample_rate: NonZeroU32,
    fade_step: usize,
    fade_steps: usize,
}

impl<T: StatefulSample> TypedStereoEq<T>
where
    T::History: PartialEq + ToPrimitive,
{
    /// Creates an empty stereo EQ that passes samples bit for bit until given a layout.
    #[must_use]
    pub fn new<S>(config: &EqConfig<S>, rate: NonZeroU32) -> Self {
        let smoothing = config.smoothing();
        let steps = fade_steps(rate, smoothing);
        Self {
            active: None,
            retiring: None,
            pending: None,
            retired: None,
            smoothing,
            sample_rate: rate,
            fade_step: steps,
            fade_steps: steps,
        }
    }

    /// Creates a stereo EQ sounding `layout` immediately without a crossfade.
    #[must_use]
    pub fn with_layout<S>(
        config: &EqConfig<S>,
        rate: NonZeroU32,
        mut layout: Box<TypedIsolatorEq<T>>,
    ) -> Self {
        layout.update_sample_rate(rate);
        Self {
            active: Some(layout),
            ..Self::new(config, rate)
        }
    }

    fn target(&self) -> Option<&TypedIsolatorEq<T>> {
        self.pending.as_deref().or(self.active.as_deref())
    }

    fn target_mut(&mut self) -> Option<&mut TypedIsolatorEq<T>> {
        self.pending.as_deref_mut().or(self.active.as_deref_mut())
    }

    /// Processes the common prefix of `left` and `right` in place without float staging.
    pub fn process(&mut self, left: &mut [T::History], right: &mut [T::History]) {
        if self.active.is_none() && self.pending.is_none() {
            return;
        }
        for (l, r) in left.iter_mut().zip(right) {
            if self.fade_step >= self.fade_steps
                && let Some(next) = self.pending.take()
            {
                self.retired = self.retiring.take();
                self.retiring = self.active.replace(next);
                self.fade_step = 0;
            }
            let Some(active) = self.active.as_deref_mut() else {
                continue;
            };
            let dry = [*l, *r];
            let mut wet = active.frame_or_reset(dry);
            if self.fade_step < self.fade_steps {
                self.fade_step += 1;
                let old = self
                    .retiring
                    .as_deref_mut()
                    .map_or(dry, |ret| ret.frame_or_reset(dry));
                if self.fade_step < self.fade_steps {
                    let (a, b) = (self.fade_step.to_f64(), self.fade_steps.to_f64());
                    let frac = a.zip(b).map_or(1.0, |(a, b)| a / b);
                    wet = [
                        T::lerp(old[0], wet[0], frac).unwrap_or(wet[0]),
                        T::lerp(old[1], wet[1], frac).unwrap_or(wet[1]),
                    ];
                }
            }
            [*l, *r] = wet;
        }
    }

    /// Returns the number of bands in the layout that receives commands.
    #[must_use]
    pub fn band_count(&self) -> usize {
        self.target().map_or(0, TypedIsolatorEq::band_count)
    }

    /// Returns the target gain of `band` in the command-addressable layout.
    #[must_use]
    pub fn target_gain(&self, band: usize) -> Option<GainDb> {
        self.target()?.gains.get(band).map(|g| g.target)
    }

    /// Returns whether `band` is killed in the command-addressable layout.
    #[must_use]
    pub fn killed(&self, band: usize) -> Option<bool> {
        self.target()?.gains.get(band).map(|g| g.killed)
    }

    /// Sets the target gain of `band` in the command-addressable layout.
    pub fn set_gain(&mut self, band: usize, gain_db: GainDb) {
        if let Some(l) = self.target_mut()
            && let Some(g) = l.gains.get_mut(band)
        {
            g.target = gain_db;
            if !g.killed {
                g.smoother.set_value(f64::from(gain_db.linear()));
            }
            l.sync_bypass();
        }
    }

    /// Sets kill state of `band` in the command-addressable layout.
    pub fn set_kill(&mut self, band: usize, on: bool) {
        if let Some(l) = self.target_mut()
            && let Some(g) = l.gains.get_mut(band)
        {
            g.set_kill(on);
            l.sync_bypass();
        }
    }

    /// Resets every band of the command-addressable layout to neutral gain with kill off.
    pub fn reset_gains(&mut self) {
        if let Some(l) = self.target_mut() {
            for g in &mut l.gains {
                g.target = GainDb::DEFAULT;
                g.set_kill(false);
            }
            l.sync_bypass();
        }
    }

    /// Stages `layout` to crossfade in once the active fade settles.
    pub fn take_layout(
        &mut self,
        mut layout: Box<TypedIsolatorEq<T>>,
    ) -> Option<Box<TypedIsolatorEq<T>>> {
        layout.update_sample_rate(self.sample_rate);
        layout
            .gains
            .iter_mut()
            .filter(|g| g.killed)
            .for_each(|g| g.set_kill(false));
        layout.sync_bypass();
        self.pending.replace(layout).or_else(|| self.retired.take())
    }

    /// Retunes every held layout and fade timer to `rate` without allocating.
    pub fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if self.sample_rate == rate {
            return;
        }
        let steps = fade_steps(rate, self.smoothing);
        if let Some((old, new)) = NonZeroUsize::new(self.fade_steps).zip(NonZeroUsize::new(steps)) {
            self.fade_step = scale_progress(self.fade_step, old, new);
        }
        (self.fade_steps, self.sample_rate) = (steps, rate);
        for l in [
            &mut self.active,
            &mut self.retiring,
            &mut self.pending,
            &mut self.retired,
        ]
        .into_iter()
        .flatten()
        {
            l.update_sample_rate(rate);
        }
    }

    /// Whether no layout fade is pending and held layouts are at rest.
    #[must_use]
    pub fn is_tail_exhausted(&self) -> bool {
        self.fade_step >= self.fade_steps
            && self.pending.is_none()
            && self
                .active
                .as_deref()
                .is_none_or(TypedIsolatorEq::is_tail_exhausted)
    }
}
