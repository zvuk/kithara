use std::{
    collections::BTreeMap,
    f64::consts::PI,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::{
    deinterleave_channel_major,
    filter::{Biquad, Coefficients, FilterError},
    interp::sinc_hann_weights,
    scale_add, sum_squares,
};
use kithara_signal::{ChannelLayout, Speakers};
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use crate::{BlobError, LoudnessSummary, PassError, blob::Writer, progress::LoudnessResume};

mod consts {
    /// Hann-windowed sinc reconstruction radius in source samples.
    pub(super) const RADIUS: usize = 8;
    pub(super) const TAPS: usize = 2 * RADIUS;
    pub(super) const HISTORY: usize = TAPS - 1;
    /// Fractional positions between samples that, with the samples, make 4x.
    pub(super) const PHASES: [f64; 3] = [0.25, 0.5, 0.75];
    /// Gating blocks span four 100 ms segments; short-term blocks thirty.
    pub(super) const MOMENTARY_SEGMENTS: usize = 4;
    pub(super) const SHORT_TERM_SEGMENTS: usize = 30;
    pub(super) const ABSOLUTE_GATE_LUFS: f64 = -70.0;
    pub(super) const INTEGRATED_RELATIVE_LU: f64 = -10.0;
    pub(super) const RANGE_RELATIVE_LU: f64 = -20.0;
    pub(super) const LOUDNESS_OFFSET: f64 = -0.691;
    pub(super) const SURROUND_WEIGHT: f64 = 1.41;
}

use consts::{HISTORY, PHASES, SHORT_TERM_SEGMENTS, TAPS};

/// BS.1770-4 gated loudness and 4x true peak over position-addressed PCM.
///
/// K-weighted, channel-weighted power is summed per 100 ms source segment,
/// so chunks may arrive out of order; gating blocks are formed only from
/// runs of complete segments. A chunk that does not continue the previous
/// one restarts the K-weighting filters and the interpolation history.
pub(crate) struct LoudnessAnalyzer {
    segment: NonZeroU32,
    k_weighting: [Coefficients<f64>; 2],
    segments: BTreeMap<u64, (u32, f64)>,
    true_peak: TruePeak,
    run: Option<Run>,
}

/// Filter and interpolation state of one contiguous source run.
struct Run {
    layout: ChannelLayout,
    next: u64,
    filter: Biquad,
    history: Vec<[f32; HISTORY]>,
    /// Trailing history samples taken from this run; interpolation windows
    /// never reach into the zeroed rest, so a run's first samples add no
    /// reconstruction overshoot of an assumed step.
    known: usize,
}

/// Largest magnitude of the samples and of three windowed-sinc phases
/// between them.
struct TruePeak {
    phases: [[f32; TAPS]; PHASES.len()],
    peak: f32,
}

impl LoudnessAnalyzer {
    pub(crate) fn new(rate: NonZeroU32) -> Self {
        let rate_hz = f64::from(rate.get());
        let shelf = {
            let (f0, gain_db, q) = (
                1_681.974_450_955_533,
                3.999_843_853_973_347,
                0.707_175_236_955_419_6,
            );
            let k = (PI * f0 / rate_hz).tan();
            let vh = 10.0_f64.powf(gain_db / 20.0);
            let vb = vh.powf(0.499_666_774_154_541_6);
            let a0 = 1.0 + k / q + k * k;
            Coefficients {
                b0: (vh + vb * k / q + k * k) / a0,
                b1: 2.0 * (k * k - vh) / a0,
                b2: (vh - vb * k / q + k * k) / a0,
                a1: 2.0 * (k * k - 1.0) / a0,
                a2: (1.0 - k / q + k * k) / a0,
            }
        };
        let highpass = {
            let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
            let k = (PI * f0 / rate_hz).tan();
            let a0 = 1.0 + k / q + k * k;
            Coefficients {
                b0: 1.0,
                b1: -2.0,
                b2: 1.0,
                a1: 2.0 * (k * k - 1.0) / a0,
                a2: (1.0 - k / q + k * k) / a0,
            }
        };
        Self {
            segment: NonZeroU32::new(rate.get().div_ceil(10)).unwrap_or(NonZeroU32::MIN),
            k_weighting: [shelf, highpass],
            segments: BTreeMap::new(),
            true_peak: TruePeak::default(),
            run: None,
        }
    }

    /// Measure interleaved `pcm` over source `range`; frames already in
    /// `coverage` keep their earlier measurement.
    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        layout: ChannelLayout,
        Range { start: at, .. }: Range<u64>,
        coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let channels = usize::from(layout.channels());
        let Some(lanes) = NonZeroUsize::new(channels).filter(|_| pcm.len() >= channels) else {
            return Ok(());
        };
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err(FilterError::Parameters.into());
        }
        let frames = pcm.len() / channels;
        let stride = NonZeroUsize::new(frames).ok_or(FilterError::Shape)?;
        let end = at + frames.to_u64().ok_or(FilterError::Shape)?;
        if !self
            .run
            .as_ref()
            .is_some_and(|run| run.layout == layout && run.next == at)
        {
            self.run = Some(self.open(lanes, layout, at, &pcm[..channels])?);
        }
        let Some(run) = self.run.as_mut() else {
            return Ok(());
        };
        let mut samples = pools
            .get_with_len::<f32>(channels * frames)
            .map_err(BlobError::from)?;
        deinterleave_channel_major(pcm, lanes, &mut samples, stride, 0..frames);
        let mut planes: Vec<&mut [f32]> = samples.chunks_exact_mut(frames).collect();
        self.true_peak.scan(pools, run, &planes)?;
        run.filter.process(&mut planes, 0..frames)?;
        run.next = end;

        let segment = u64::from(self.segment.get());
        for gap in coverage.gaps(&(at..end)) {
            let mut start = gap.start;
            while start < gap.end {
                let index = start / segment;
                let stop = gap.end.min((index + 1) * segment);
                let from = usize::try_from(start - at).map_err(|_| FilterError::Shape)?;
                let to = usize::try_from(stop - at).map_err(|_| FilterError::Shape)?;
                let power: f64 = planes
                    .iter()
                    .enumerate()
                    .map(|(channel, plane)| {
                        weight(layout, channel) * f64::from(sum_squares(&plane[from..to]))
                    })
                    .sum();
                let entry = self.segments.entry(index).or_insert((0, 0.0));
                entry.0 += u32::try_from(to - from).map_err(|_| FilterError::Shape)?;
                entry.1 += power;
                start = stop;
            }
        }
        Ok(())
    }

    fn open(
        &self,
        lanes: NonZeroUsize,
        layout: ChannelLayout,
        at: u64,
        first: &[f32],
    ) -> Result<Run, FilterError> {
        let mut filter = Biquad::new(lanes, NonZeroUsize::MIN.saturating_add(1))?;
        for (section, coefficients) in self.k_weighting.iter().enumerate() {
            filter.retune(section, *coefficients)?;
        }
        // Source frame zero follows silence; a later run starts from its
        // first level instead of a step out of silence.
        if at > 0 {
            filter.settle(first)?;
        }
        Ok(Run {
            layout,
            next: at,
            filter,
            history: vec![[0.0; HISTORY]; lanes.get()],
            known: 0,
        })
    }

    /// Gated integrated loudness, true peak and loudness range of the
    /// complete segments so far; `None` while no block passes the gates.
    pub(crate) fn snapshot<S>(
        &self,
        pools: &PoolRegion<S>,
    ) -> Result<Option<LoudnessSummary>, BlobError>
    where
        S: HasPool<f32>,
    {
        let momentary = || self.blocks(consts::MOMENTARY_SEGMENTS);
        let Some(threshold) = gate(momentary(), consts::INTEGRATED_RELATIVE_LU) else {
            return Ok(None);
        };
        let (sum, count) = momentary()
            .filter(|power| *power > threshold)
            .fold((0.0, 0_u32), |(sum, count), power| (sum + power, count + 1));
        let integrated = lufs(sum / f64::from(count));

        let short_term = || self.blocks(SHORT_TERM_SEGMENTS);
        let mut kept = pools.get::<f32>();
        if let Some(threshold) = gate(short_term(), consts::RANGE_RELATIVE_LU) {
            for power in short_term().filter(|power| *power > threshold) {
                kept.try_extend_from_slice(&[lufs(power).to_f32().ok_or(BlobError::Corrupt)?])?;
            }
        }
        kept.sort_by(f32::total_cmp);
        let at = |share: f64| {
            let last = kept.len().checked_sub(1)?.to_f64()?;
            kept.get((last * share).round().to_usize()?).copied()
        };
        let range = at(0.95).zip(at(0.10)).map(|(high, low)| high - low);
        LoudnessSummary::new(
            integrated.to_f32().ok_or(BlobError::Corrupt)?,
            20.0 * self.true_peak.peak.log10(),
            range,
        )
        .map(Some)
    }

    /// Mean powers of `len` consecutive complete segments, one per segment.
    fn blocks(&self, len: usize) -> impl Iterator<Item = f64> + '_ {
        let complete = self.segment.get();
        let frames = f64::from(complete) * len.to_f64().unwrap_or(f64::INFINITY);
        let mut ring = [0.0; SHORT_TERM_SEGMENTS];
        let mut filled = 0;
        let mut previous: Option<u64> = None;
        self.segments
            .iter()
            .filter_map(move |(&index, &(measured, power))| {
                let contiguous = previous.is_some_and(|last| last + 1 == index);
                previous = (measured == complete).then_some(index);
                previous?;
                filled = if contiguous { filled + 1 } else { 1 };
                ring.rotate_right(1);
                ring[0] = power;
                (filled >= len).then(|| ring[..len].iter().sum::<f64>() / frames)
            })
    }

    pub(crate) fn write_resume(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u32(self.segment.get());
        writer.write_f32(self.true_peak.peak);
        writer.write_len(self.segments.len());
        for (index, (frames, power)) in &self.segments {
            writer.write_u64(*index);
            writer.write_u32(*frames);
            writer.write_f64(*power);
        }
        bytes
    }

    pub(crate) fn restore(&mut self, resume: LoudnessResume) -> Result<(), BlobError> {
        if resume.segment != self.segment {
            return Err(BlobError::Corrupt);
        }
        self.true_peak.peak = resume.peak;
        self.segments = resume
            .segments
            .into_iter()
            .map(|(index, frames, power)| (index, (frames, power)))
            .collect();
        self.run = None;
        Ok(())
    }
}

impl Default for TruePeak {
    fn default() -> Self {
        let radius = consts::RADIUS.to_f64().unwrap_or_default();
        let phases = PHASES.map(|fraction| {
            // Distances from the point between the window's middle samples,
            // newest sample first; the taps run oldest first.
            let mut weights = [0.0; TAPS];
            sinc_hann_weights(fraction - radius, 1.0, radius, &mut weights);
            let gain: f64 = weights.iter().sum();
            let mut taps = [0.0; TAPS];
            for (tap, weight) in taps.iter_mut().zip(weights.iter().rev()) {
                *tap = (weight / gain).to_f32().unwrap_or_default();
            }
            taps
        });
        Self { phases, peak: 0.0 }
    }
}

impl TruePeak {
    /// Raise the peak over `planes`, continuing `run`'s history.
    fn scan<S>(
        &mut self,
        pools: &PoolRegion<S>,
        run: &mut Run,
        planes: &[&mut [f32]],
    ) -> Result<(), BlobError>
    where
        S: HasPool<f32>,
    {
        let mut raw = pools.get::<f32>();
        let mut interpolated = pools.get::<f32>();
        for (history, plane) in run.history.iter_mut().zip(planes) {
            raw.clear();
            raw.try_extend_from_slice(history)?;
            raw.try_extend_from_slice(plane)?;
            let real = &raw[HISTORY - run.known..];
            for phase in &self.phases {
                interpolated.clear();
                interpolated.ensure_len(real.len().saturating_sub(HISTORY))?;
                for (offset, tap) in phase.iter().enumerate() {
                    scale_add(&real[offset..], *tap, &mut interpolated);
                }
                self.peak = interpolated
                    .iter()
                    .fold(self.peak, |peak, x| peak.max(x.abs()));
            }
            self.peak = plane.iter().fold(self.peak, |peak, x| peak.max(x.abs()));
            history.copy_from_slice(&raw[raw.len() - HISTORY..]);
        }
        run.known = (run.known + planes.first().map_or(0, |plane| plane.len())).min(HISTORY);
        Ok(())
    }
}

/// BS.1770-4 channel weight of `channel` in `layout`: surrounds weigh 1.41,
/// the LFE is excluded, and front or unspecified channels weigh 1.
fn weight(layout: ChannelLayout, channel: usize) -> f64 {
    let surround =
        Speakers::BACK_LEFT | Speakers::BACK_RIGHT | Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT;
    match layout
        .speakers()
        .and_then(|speakers| speakers.iter().nth(channel))
    {
        Some(Speakers::LFE) => 0.0,
        Some(speaker) if speaker.intersects(surround) => consts::SURROUND_WEIGHT,
        _ => 1.0,
    }
}

/// Power threshold of the absolute gate and of `relative_lu` below the mean
/// of the blocks above it; `None` when no block passes the absolute gate.
fn gate(blocks: impl Iterator<Item = f64>, relative_lu: f64) -> Option<f64> {
    let absolute = power(consts::ABSOLUTE_GATE_LUFS);
    let (sum, count) = blocks
        .filter(|power| *power > absolute)
        .fold((0.0, 0_u32), |(sum, count), power| (sum + power, count + 1));
    (count > 0).then(|| absolute.max(sum / f64::from(count) * 10.0_f64.powf(relative_lu / 10.0)))
}

fn lufs(power: f64) -> f64 {
    consts::LOUDNESS_OFFSET + 10.0 * power.log10()
}

fn power(lufs: f64) -> f64 {
    10.0_f64.powf((lufs - consts::LOUDNESS_OFFSET) / 10.0)
}
