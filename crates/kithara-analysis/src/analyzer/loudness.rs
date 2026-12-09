use std::{
    collections::BTreeMap,
    f64::consts::PI,
    mem,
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

use crate::{
    ActiveBounds, BlobError, LoudnessSummary, PassError,
    blob::{Writer, energy::write_layout},
    consts::ACTIVE_THRESHOLD_DBFS,
    progress::LoudnessResume,
};

mod consts {
    /// Hann-windowed sinc reconstruction radius in source samples.
    pub(super) const RADIUS: usize = 8;
    pub(super) const TAPS: usize = 2 * RADIUS;
    pub(super) const HISTORY: usize = TAPS - 1;
    /// Fractional positions between samples that, with the samples, make 4x.
    pub(super) const PHASES: [f64; 3] = [0.25, 0.5, 0.75];
    pub(super) const LOUDNESS_OFFSET: f64 = -0.691;
}

use consts::{HISTORY, PHASES, TAPS};

/// BS.1770-4 gated loudness and 4x true peak over position-addressed PCM,
/// measured per 100 ms source segment whatever order the source arrives in.
pub(crate) struct LoudnessAnalyzer {
    /// Raw interleaved PCM a later measurement still needs, by first frame.
    retained: BTreeMap<u64, Vec<f32>>,
    segments: BTreeMap<u64, Segment>,
    segment: NonZeroU32,
    layout: Option<ChannelLayout>,
    run: Option<Run>,
    /// Frames whose powers are in `segments`.
    measured: RangeSet<u64>,
    true_peak: TruePeak,
    k_weighting: [Coefficients<f64>; 2],
    /// Whether this meter owns the pass's active bounds.
    bounds: bool,
}

/// Power sums of the measured frames of one segment.
#[derive(Default)]
struct Segment {
    k_power: f64,
    raw_power: f64,
    frames: u32,
}

/// The K-weighting filters as they stand at source frame `next`.
struct Run {
    filter: Biquad,
    next: u64,
}

/// Largest magnitude of the samples and of three windowed-sinc phases
/// between them. Sinc weights are measured from the point between the
/// window's middle samples, newest first; each phase's taps run oldest first.
struct TruePeak {
    phases: [[f32; TAPS]; PHASES.len()],
    peak: f32,
}

/// Admission and measurement of source frames.
impl LoudnessAnalyzer {
    pub(crate) fn new(rate: NonZeroU32, bounds: bool) -> Self {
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
            bounds,
            retained: BTreeMap::new(),
            segments: BTreeMap::new(),
            segment: NonZeroU32::new(rate.get().div_ceil(10)).unwrap_or(NonZeroU32::MIN),
            layout: None,
            run: None,
            measured: RangeSet::new(),
            true_peak: TruePeak::default(),
            k_weighting: [shelf, highpass],
        }
    }

    /// Whether a range in `layout` fits the pass: it has channels and matches a fixed layout.
    pub(crate) fn accepts(&self, layout: ChannelLayout) -> bool {
        layout.channels() > 0 && self.layout.is_none_or(|fixed| fixed == layout)
    }

    /// Add the powers of planes from source frame `from` over `start..end` to
    /// their segments.
    fn accumulate(
        &mut self,
        planes: &[&mut [f32]],
        weights: &[f64],
        from: u64,
        Range { mut start, end }: Range<u64>,
        add: impl Fn(&mut Segment, u32, f64),
    ) -> Result<(), BlobError> {
        let segment = u64::from(self.segment.get());
        while start < end {
            let index = start / segment;
            let stop = end.min((index + 1) * segment);
            let (low, high) = (frame_index(start - from)?, frame_index(stop - from)?);
            let power = planes
                .iter()
                .zip(weights)
                .map(|(plane, weight)| {
                    plane
                        .get(low..high)
                        .map(|part| weight * f64::from(sum_squares(part)))
                        .ok_or(BlobError::Corrupt)
                })
                .sum::<Result<f64, BlobError>>()?;
            let frames = u32::try_from(high - low).map_err(|_| BlobError::TooLarge)?;
            add(self.segments.entry(index).or_default(), frames, power);
            start = stop;
        }
        Ok(())
    }

    /// K-weighting filters at rest.
    fn filter(&self, lanes: NonZeroUsize) -> Result<Biquad, FilterError> {
        let mut filter = Biquad::new(lanes, NonZeroUsize::MIN.saturating_add(1))?;
        for (section, coefficients) in self.k_weighting.iter().enumerate() {
            filter.retune(section, *coefficients)?;
        }
        Ok(filter)
    }

    /// Copy retained frames `start..end` into interleaved `out`.
    fn gather(
        &self,
        Range { start, end }: Range<u64>,
        channels: usize,
        out: &mut [f32],
    ) -> Result<(), BlobError> {
        let first = self
            .retained
            .range(..=start)
            .next_back()
            .map_or(start, |(at, _)| *at);
        let mut cursor = start;
        for (&at, block) in self.retained.range(first..end) {
            let stop = at + frame_count(block.len() / channels)?;
            if stop <= cursor {
                continue;
            }
            if at > cursor {
                break;
            }
            let stop = stop.min(end);
            let source = block
                .get(frame_index(cursor - at)? * channels..frame_index(stop - at)? * channels)
                .ok_or(BlobError::Corrupt)?;
            let offset = frame_index(cursor - start)? * channels;
            out.get_mut(offset..offset + source.len())
                .ok_or(BlobError::Corrupt)?
                .copy_from_slice(source);
            cursor = stop;
        }
        if cursor == end {
            Ok(())
        } else {
            Err(BlobError::Corrupt)
        }
    }

    /// Fix the pass layout once a range in it was admitted.
    pub(crate) fn latch(&mut self, layout: ChannelLayout) {
        self.layout.get_or_insert(layout);
    }

    /// Source frames read before `start`: the segment the filters settle
    /// over, or only the true-peak history when `cached` filters stand there.
    fn lead(&self, start: u64, cached: bool) -> u64 {
        let context = start.min(u64::from(self.segment.get()));
        if cached {
            context.min(u64::try_from(HISTORY).unwrap_or(u64::MAX))
        } else {
            context
        }
    }

    /// Measure source frames `span` from the retained segment before them.
    /// The K-weighting filters forget their state well within one segment,
    /// so a measured frame depends on no source earlier than that.
    fn measure<S>(
        &mut self,
        pools: &PoolRegion<S>,
        layout: ChannelLayout,
        span: Range<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let channels = usize::from(layout.channels());
        let cached = self.run.take().filter(|run| run.next == span.start);
        let from = span.start - self.lead(span.start, cached.is_some());
        let frames = frame_index(span.end - from)?;
        let mut samples = pools
            .get_with_len::<f32>(channels * frames)
            .map_err(BlobError::from)?;
        self.read(pools, channels, from..span.end, &mut samples)?;
        let mut planes: Vec<&mut [f32]> = samples.chunks_exact_mut(frames).collect();
        self.true_peak
            .scan(pools, &planes, frame_index(span.start - from)?)?;
        let unweighted = vec![1.0; channels];
        self.accumulate(
            &planes,
            &unweighted,
            from,
            span.clone(),
            |sums, _, power| {
                sums.raw_power += power;
            },
        )?;
        self.weigh(&mut planes, cached, layout, from, span)
    }

    /// Keep the raw frames an unmeasured frame still needs: the frame itself
    /// and the segment of source before it. A block that is mostly needed
    /// stays whole, so trimming copies each frame a bounded number of times.
    fn prune(&mut self, channels: usize) -> Result<(), BlobError> {
        let context = u64::from(self.segment.get());
        let Some(first) = self.retained.keys().next().copied() else {
            return Ok(());
        };
        let mut end = first;
        for (start, block) in &self.retained {
            end = end.max(start + frame_count(block.len() / channels)?);
        }
        let mut keep = RangeSet::new();
        for gap in self.measured.gaps(&(first..end + context)) {
            keep.insert(gap.start.saturating_sub(context)..gap.end);
        }
        for (start, block) in mem::take(&mut self.retained) {
            let stop = start + frame_count(block.len() / channels)?;
            let needed: u64 = keep
                .overlapping(&(start..stop))
                .map(|part| part.end.min(stop) - part.start.max(start))
                .sum();
            if 2 * needed >= stop - start {
                self.retained.insert(start, block);
                continue;
            }
            for part in keep.overlapping(&(start..stop)) {
                let (from, to) = (part.start.max(start), part.end.min(stop));
                let kept = block
                    .get(frame_index(from - start)? * channels..frame_index(to - start)? * channels)
                    .ok_or(BlobError::Corrupt)?;
                self.retained.insert(from, kept.to_vec());
            }
        }
        Ok(())
    }

    /// Take interleaved `pcm` at source frame `range.start`; frames already in
    /// `coverage` keep their earlier measurement. A frame is measured once the
    /// segment before it, or everything from frame zero, has arrived.
    pub(crate) fn push<S>(
        &mut self,
        pools: &PoolRegion<S>,
        pcm: &[f32],
        Range { start: at, .. }: Range<u64>,
        coverage: &RangeSet<u64>,
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let Some(layout) = self.layout else {
            return Ok(());
        };
        let channels = usize::from(layout.channels());
        let frames = pcm.len().checked_div(channels).unwrap_or(0);
        if frames == 0 {
            return Ok(());
        }
        if pcm.iter().any(|sample| !sample.is_finite()) {
            return Err(FilterError::Parameters.into());
        }
        let end = at + frame_count(frames)?;
        let mut delivered = coverage.clone();
        for gap in coverage.gaps(&(at..end)) {
            let part = pcm
                .get(frame_index(gap.start - at)? * channels..frame_index(gap.end - at)? * channels)
                .ok_or(BlobError::Corrupt)?;
            self.retained.insert(gap.start, part.to_vec());
            delivered.insert(gap);
        }
        let context = u64::from(self.segment.get());
        let reach = end + context;
        let mut due = RangeSet::new();
        for run in delivered.overlapping(&(at..reach)) {
            let first = if run.start == 0 {
                0
            } else {
                run.start + context
            };
            let span = first.max(at)..run.end.min(reach);
            if span.start < span.end {
                due.extend(self.measured.gaps(&span));
            }
        }
        for span in due.iter() {
            self.measure(pools, layout, span.clone())?;
        }
        self.prune(channels)?;
        Ok(())
    }

    /// Retained frames `span` as one plane per channel in `out`.
    fn read<S>(
        &self,
        pools: &PoolRegion<S>,
        channels: usize,
        span: Range<u64>,
        out: &mut [f32],
    ) -> Result<(), PassError>
    where
        S: HasPool<f32>,
    {
        let lanes = NonZeroUsize::new(channels).ok_or(FilterError::Shape)?;
        let frames = frame_index(span.end - span.start)?;
        let stride = NonZeroUsize::new(frames).ok_or(FilterError::Shape)?;
        let mut interleaved = pools
            .get_with_len::<f32>(channels * frames)
            .map_err(BlobError::from)?;
        self.gather(span, channels, &mut interleaved)?;
        deinterleave_channel_major(&interleaved, lanes, out, stride, 0..frames);
        Ok(())
    }

    /// K-weight `planes`, read from source frame `from`, and add their powers
    /// over `span`: `cached` filters continue at `span`, fresh ones settle over
    /// the whole read. The filters then stand at the end of `span`.
    fn weigh(
        &mut self,
        planes: &mut [&mut [f32]],
        cached: Option<Run>,
        layout: ChannelLayout,
        from: u64,
        span: Range<u64>,
    ) -> Result<(), PassError> {
        let lanes = NonZeroUsize::new(planes.len()).ok_or(FilterError::Shape)?;
        let frames = planes.first().map_or(0, |plane| plane.len());
        let (mut filter, filtered) = match cached {
            Some(run) => (run.filter, frame_index(span.start - from)?),
            None => (self.filter(lanes)?, 0),
        };
        filter.process(planes, filtered..frames)?;
        let weights: Vec<f64> = (0..planes.len())
            .map(|channel| weight(layout, channel))
            .collect();
        self.accumulate(
            planes,
            &weights,
            from,
            span.clone(),
            |sums, frames, power| {
                sums.frames += frames;
                sums.k_power += power;
            },
        )?;
        self.run = Some(Run {
            filter,
            next: span.end,
        });
        self.measured.insert(span);
        Ok(())
    }
}

/// Gated summaries, active bounds and resume state of the measured frames.
impl LoudnessAnalyzer {
    /// Short-term blocks span thirty 100 ms segments.
    const SHORT_TERM_SEGMENTS: usize = 30;

    /// First and last measured frames of the segments whose unweighted mean
    /// channel power exceeds the active threshold, when this meter owns them.
    pub(crate) fn active_bounds(&self) -> Result<Option<ActiveBounds>, BlobError> {
        let Some(channels) = self
            .layout
            .filter(|_| self.bounds)
            .map(|layout| f64::from(layout.channels()))
        else {
            return Ok(None);
        };
        let threshold = 10.0_f64.powf(f64::from(ACTIVE_THRESHOLD_DBFS) / 10.0);
        let segment = u64::from(self.segment.get());
        let mut active = self
            .segments
            .iter()
            .filter(|(_, sums)| sums.raw_power > threshold * channels * f64::from(sums.frames))
            .map(|(&index, _)| index * segment..(index + 1) * segment);
        let Some(first) = active.next() else {
            return Ok(None);
        };
        let last = active.next_back().unwrap_or_else(|| first.clone());
        let start = self
            .measured
            .overlapping(&first)
            .next()
            .map(|run| run.start.max(first.start));
        let end = self
            .measured
            .overlapping(&last)
            .next_back()
            .map(|run| run.end.min(last.end));
        start
            .zip(end)
            .map(|(start, end)| ActiveBounds::new(start, end - 1, ACTIVE_THRESHOLD_DBFS))
            .transpose()
    }

    /// Mean powers of `len` consecutive complete segments, one per segment.
    fn blocks(&self, len: usize) -> impl Iterator<Item = f64> + '_ {
        let complete = self.segment.get();
        let frames = f64::from(complete) * len.to_f64().unwrap_or(f64::INFINITY);
        let mut ring = [0.0; Self::SHORT_TERM_SEGMENTS];
        let mut filled = 0;
        let mut previous: Option<u64> = None;
        self.segments.iter().filter_map(move |(&index, sums)| {
            let contiguous = previous.is_some_and(|last| last + 1 == index);
            previous = (sums.frames == complete).then_some(index);
            previous?;
            filled = if contiguous { filled + 1 } else { 1 };
            ring.rotate_right(1);
            ring[0] = sums.k_power;
            (filled >= len).then(|| ring[..len].iter().sum::<f64>() / frames)
        })
    }

    pub(crate) fn restore(&mut self, resume: LoudnessResume) -> Result<(), BlobError> {
        if resume.segment != self.segment {
            return Err(BlobError::Corrupt);
        }
        self.retained = resume
            .retained
            .into_iter()
            .map(|(start, block)| (start, block.into_vec()))
            .collect();
        self.segments = resume
            .segments
            .into_iter()
            .map(|(index, frames, k_power, raw_power)| {
                (
                    index,
                    Segment {
                        k_power,
                        raw_power,
                        frames,
                    },
                )
            })
            .collect();
        self.layout = resume.layout;
        self.run = None;
        self.measured = resume.measured.into_iter().collect();
        self.true_peak.peak = resume.peak;
        Ok(())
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
        /// Gating blocks span four 100 ms segments.
        const MOMENTARY_SEGMENTS: usize = 4;
        const INTEGRATED_RELATIVE_LU: f64 = -10.0;
        const RANGE_RELATIVE_LU: f64 = -20.0;

        let momentary = || self.blocks(MOMENTARY_SEGMENTS);
        let Some(threshold) = gate(momentary(), INTEGRATED_RELATIVE_LU) else {
            return Ok(None);
        };
        let (sum, count) = momentary()
            .filter(|power| *power > threshold)
            .fold((0.0, 0_u32), |(sum, count), power| (sum + power, count + 1));
        let integrated = lufs(sum / f64::from(count));

        let short_term = || self.blocks(Self::SHORT_TERM_SEGMENTS);
        let mut kept = pools.get::<f32>();
        if let Some(threshold) = gate(short_term(), RANGE_RELATIVE_LU) {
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

    pub(crate) fn write_resume(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u32(self.segment.get());
        write_layout(&mut writer, self.layout);
        writer.write_f32(self.true_peak.peak);
        writer.write_len(self.measured.iter().count());
        for run in self.measured.iter() {
            writer.write_u64(run.start);
            writer.write_u64(run.end);
        }
        writer.write_len(self.segments.len());
        for (index, sums) in &self.segments {
            writer.write_u64(*index);
            writer.write_u32(sums.frames);
            writer.write_f64(sums.k_power);
            writer.write_f64(sums.raw_power);
        }
        writer.write_len(self.retained.len());
        for (start, block) in &self.retained {
            writer.write_u64(*start);
            writer.write_samples(block);
        }
        bytes
    }
}

impl Default for TruePeak {
    fn default() -> Self {
        let radius = consts::RADIUS.to_f64().unwrap_or_default();
        let phases = PHASES.map(|fraction| {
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
    /// Raise the peak over samples `measured..` of `planes` and over the
    /// windows ending there, reading at most a window of history before them.
    fn scan<S>(
        &mut self,
        pools: &PoolRegion<S>,
        planes: &[&mut [f32]],
        measured: usize,
    ) -> Result<(), BlobError>
    where
        S: HasPool<f32>,
    {
        let lead = measured.min(HISTORY);
        let mut interpolated = pools.get::<f32>();
        for plane in planes {
            let real = plane.get(measured - lead..).ok_or(BlobError::Corrupt)?;
            if real.len() >= TAPS {
                for phase in &self.phases {
                    interpolated.clear();
                    interpolated.ensure_len(real.len() - HISTORY)?;
                    for (offset, tap) in phase.iter().enumerate() {
                        if let Some(window) = real.get(offset..) {
                            scale_add(window, *tap, &mut interpolated);
                        }
                    }
                    self.peak = interpolated
                        .iter()
                        .fold(self.peak, |peak, x| peak.max(x.abs()));
                }
            }
            if let Some(samples) = real.get(lead..) {
                self.peak = samples.iter().fold(self.peak, |peak, x| peak.max(x.abs()));
            }
        }
        Ok(())
    }
}

fn frame_count(frames: usize) -> Result<u64, BlobError> {
    frames.to_u64().ok_or(BlobError::TooLarge)
}

fn frame_index(frames: u64) -> Result<usize, BlobError> {
    frames.to_usize().ok_or(BlobError::TooLarge)
}

/// Power threshold of the absolute gate and of `relative_lu` below the mean
/// of the blocks above it; `None` when no block passes the absolute gate.
fn gate(blocks: impl Iterator<Item = f64>, relative_lu: f64) -> Option<f64> {
    const ABSOLUTE_GATE_LUFS: f64 = -70.0;

    let absolute = power(ABSOLUTE_GATE_LUFS);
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

/// BS.1770-4 channel weight of `channel` in `layout`: surrounds weigh 1.41,
/// the LFE is excluded, and front or unspecified channels weigh 1.
fn weight(layout: ChannelLayout, channel: usize) -> f64 {
    const SURROUND_WEIGHT: f64 = 1.41;

    let surround =
        Speakers::BACK_LEFT | Speakers::BACK_RIGHT | Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT;
    match layout
        .speakers()
        .and_then(|speakers| speakers.iter().nth(channel))
    {
        Some(Speakers::LFE) => 0.0,
        Some(speaker) if speaker.intersects(surround) => SURROUND_WEIGHT,
        _ => 1.0,
    }
}
