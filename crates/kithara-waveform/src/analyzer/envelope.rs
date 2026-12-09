use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_dsp::filter::{Biquad, Coefficients, FilterError, Hertz, Type};

use super::{BandPower, waveform::Columns};
use crate::{AnalysisParams, AnalyzerError, BandLayout, bucket::quantize, consts};

/// The two bands a five-band layout makes of the display's high band, per side:
/// lanes are left upper-mid, left top, right upper-mid, right top.
struct Top {
    filter: Biquad,
    samples: SampleBuffer,
}

impl Top {
    /// The two extra banks of a five-band layout, none for four bands.
    fn new<S>(
        layout: BandLayout,
        high_edge: f64,
        rate: u32,
        frames: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Option<Self>, AnalyzerError>
    where
        S: HasPool<f32>,
    {
        let BandLayout::Five { split_hz } = layout else {
            return Ok(None);
        };
        if !split_hz.is_finite() || split_hz <= high_edge {
            return Err(FilterError::Parameters.into());
        }
        let mut filter = Biquad::new(
            NonZeroUsize::MIN.saturating_add(3),
            NonZeroUsize::MIN.saturating_add(3),
        )?;
        let high = design(Type::HighPass, high_edge, rate)?;
        let split_low = design(Type::LowPass, split_hz, rate)?;
        let split_high = design(Type::HighPass, split_hz, rate)?;
        for side in [0, 2] {
            lr4(&mut filter, side, 0, high)?;
            lr4(&mut filter, side, 2, split_low)?;
            lr4(&mut filter, side + 1, 0, split_high)?;
        }
        Ok(Some(Self {
            filter,
            samples: pools.get_with_len::<f32>(frames * 4)?,
        }))
    }

    /// Replace the display's single high band with the two split bands over `span`.
    fn add_power(&self, mean: &mut [[f64; BandPower::CHANNELS]; 2], span: Range<usize>) {
        for sum in mean.iter_mut() {
            sum[4] = 0.0;
        }
        for filtered in &self.samples.as_chunks::<4>().0[span] {
            for (side, sum) in mean.iter_mut().enumerate() {
                sum[4] += f64::from(filtered[side * 2]).powi(2);
                sum[5] += f64::from(filtered[side * 2 + 1]).powi(2);
            }
        }
    }

    fn run(
        &mut self,
        samples: &[f32],
        valid_frames: usize,
        frames: usize,
    ) -> Result<(), AnalyzerError> {
        let lanes = self.samples.as_chunks_mut::<4>().0;
        for (target, frame) in lanes
            .iter_mut()
            .zip(samples.as_chunks::<2>().0)
            .take(valid_frames)
        {
            let [left, right] = *frame;
            *target = [left, left, right, right];
        }
        lanes[valid_frames..].fill([0.0; 4]);
        self.filter.process_window(&mut self.samples, 0..frames)?;
        Ok(())
    }
}

pub(super) struct Envelope {
    filter: Biquad,
    samples: SampleBuffer,
    top: Option<Top>,
    gain: [f32; 4],
    bands: usize,
    column_frames: usize,
}

impl Envelope {
    pub(super) fn new<S>(
        rate: u32,
        params: AnalysisParams,
        column_frames: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, AnalyzerError>
    where
        S: HasPool<f32>,
    {
        let edges = params.band_edges_hz();
        let gain = params.band_gain();
        validate(&edges, &gain)?;
        let frames = column_frames * consts::WINDOW_COLUMNS;
        Ok(Self {
            gain,
            column_frames,
            filter: display_bank(edges, rate)?,
            top: Top::new(params.layout(), edges[2], rate, frames, pools)?,
            bands: params.layout().bands(),
            samples: pools.get_with_len::<f32>(frames * 8)?,
        })
    }

    /// Per-side mean square of the raw samples and of each measured band over
    /// the window body `span`.
    fn mean_power(
        &self,
        samples: &[f32],
        span: Range<usize>,
        count: NonZeroU32,
    ) -> Result<[[f64; BandPower::CHANNELS]; 2], AnalyzerError> {
        let mut mean = [[0.0; BandPower::CHANNELS]; 2];
        let lanes = self.samples.as_chunks::<8>().0;
        for (filtered, raw) in lanes[span.clone()]
            .iter()
            .zip(samples[span.start * 2..span.end * 2].as_chunks::<2>().0)
        {
            for (side, (sum, sample)) in mean.iter_mut().zip(raw).enumerate() {
                sum[0] += f64::from(*sample).powi(2);
                for (target, lane) in sum[1..].iter_mut().zip([0, 4, 5, 1]) {
                    *target += f64::from(filtered[lane + side * 2]).powi(2);
                }
            }
        }
        if let Some(top) = &self.top {
            top.add_power(&mut mean, span);
        }
        for value in mean.iter_mut().flatten() {
            *value /= f64::from(count.get());
            if !value.is_finite() {
                return Err(FilterError::Parameters.into());
            }
        }
        Ok(mean)
    }

    pub(super) fn reduce(
        &mut self,
        samples: &[f32],
        first: bool,
        valid_frames: usize,
        peaks: bool,
        power: bool,
    ) -> Result<(Option<Box<Columns>>, BandPower), AnalyzerError> {
        let frames = self.column_frames * consts::WINDOW_COLUMNS;
        let lanes = self.samples.as_chunks_mut::<8>().0;
        for (target, frame) in lanes
            .iter_mut()
            .zip(samples.as_chunks::<2>().0)
            .take(valid_frames)
        {
            let [left, right] = *frame;
            *target = [left, left, right, right, left, left, right, right];
        }
        lanes[valid_frames..].fill([0.0; 8]);
        self.filter.process_window(&mut self.samples, 0..frames)?;
        if let Some(top) = &mut self.top {
            top.run(samples, valid_frames, frames)?;
        }
        let mut columns = peaks.then(|| Box::new([[0; 8]; consts::COLUMNS]));
        let offset = if first { 0 } else { frames / 4 };
        let lanes = self.samples.as_chunks::<8>().0;
        let end = valid_frames.min(offset + self.column_frames * consts::COLUMNS);
        let body = &lanes[offset.min(end)..end];
        let count = u32::try_from(body.len()).map_err(|_| FilterError::Shape)?;
        let count = NonZeroU32::new(count).ok_or(FilterError::Shape)?;
        let mean = if power {
            self.mean_power(samples, offset..end, count)?
        } else {
            [[0.0; BandPower::CHANNELS]; 2]
        };
        for (column, chunk) in columns
            .iter_mut()
            .flat_map(|columns| columns.iter_mut())
            .zip(body.chunks(self.column_frames))
        {
            let mut peaks = [0.0_f32; 8];
            for frame in chunk {
                peaks = [
                    peaks[0].max(frame[0].abs()),
                    peaks[1].max(frame[1].abs()),
                    peaks[2].max(frame[2].abs()),
                    peaks[3].max(frame[3].abs()),
                    peaks[4].max(frame[4].abs()),
                    peaks[5].max(frame[5].abs()),
                    peaks[6].max(frame[6].abs()),
                    peaks[7].max(frame[7].abs()),
                ];
            }
            let peaks = [0, 4, 5, 1, 2, 6, 7, 3].map(|lane| peaks[lane]);
            for (lane, (height, peak)) in column.iter_mut().zip(peaks).enumerate() {
                *height = quantize((self.gain[lane % 4] * peak).min(1.0).sqrt());
            }
        }
        Ok((
            columns,
            BandPower {
                mean,
                frames: count,
                bands: self.bands,
            },
        ))
    }
}

fn validate(edges: &[f64; 3], gain: &[f32; 4]) -> Result<(), FilterError> {
    if edges.iter().any(|edge| !edge.is_finite() || *edge <= 0.0)
        || edges.windows(2).any(|pair| pair[0] >= pair[1])
        || gain.iter().any(|gain| !gain.is_finite() || *gain < 0.0)
    {
        return Err(FilterError::Parameters);
    }
    Ok(())
}

/// The four-band display bank: left and right low, high and the two mid bands.
fn display_bank(edges: [f64; 3], rate: u32) -> Result<Biquad, FilterError> {
    let mut filter = Biquad::new(
        NonZeroUsize::MIN.saturating_add(7),
        NonZeroUsize::MIN.saturating_add(3),
    )?;
    for (planes, kind, cutoff) in [
        ([0, 2], Type::LowPass, edges[0]),
        ([1, 3], Type::HighPass, edges[2]),
        ([4, 6], Type::HighPass, edges[0]),
        ([5, 7], Type::HighPass, edges[1]),
    ] {
        let coefficients = design(kind, cutoff, rate)?;
        for plane in planes {
            lr4(&mut filter, plane, 0, coefficients)?;
        }
    }
    for (planes, cutoff) in [([4, 6], edges[1]), ([5, 7], edges[2])] {
        let coefficients = design(Type::LowPass, cutoff, rate)?;
        for plane in planes {
            lr4(&mut filter, plane, 2, coefficients)?;
        }
    }
    Ok(filter)
}

fn lr4(
    filter: &mut Biquad,
    plane: usize,
    section: usize,
    design: Coefficients<f64>,
) -> Result<(), FilterError> {
    filter.retune_plane(plane, section, design)?;
    filter.retune_plane(plane, section + 1, design)
}

fn design(kind: Type<f64>, cutoff: f64, rate: u32) -> Result<Coefficients<f64>, FilterError> {
    if cutoff >= f64::from(rate) * 0.5 {
        let b0 = if matches!(kind, Type::LowPass) {
            1.0
        } else {
            0.0
        };
        return Ok(Coefficients {
            b0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        });
    }
    Coefficients::from_params(
        kind,
        Hertz::from_hz(f64::from(rate)).map_err(|_| FilterError::Parameters)?,
        Hertz::from_hz(cutoff).map_err(|_| FilterError::Parameters)?,
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .map_err(|_| FilterError::Parameters)
}
