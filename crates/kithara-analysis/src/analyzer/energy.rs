use std::{collections::BTreeMap, num::NonZeroU32, ops::Range};

use kithara_signal::ChannelLayout;
use kithara_waveform::BandPower;
use num_traits::ToPrimitive;

use crate::{
    ActiveBounds, BlobError, EnergyMap, RangeSet,
    blob::{Writer, energy::write_layout},
    consts,
    progress::EnergyResume,
};

/// Native-window measurements from the waveform owner's single LR4 pass.
/// The first admitted range fixes the pass's source layout.
pub(crate) struct EnergyAnalyzer {
    windows: BTreeMap<u64, (u32, [f64; EnergyMap::CHANNELS])>,
    body: NonZeroU32,
    rate: NonZeroU32,
    step: NonZeroU32,
    bands: usize,
    layout: Option<ChannelLayout>,
}

impl EnergyAnalyzer {
    pub(crate) fn new(
        rate: NonZeroU32,
        body: NonZeroU32,
        windows: NonZeroU32,
        bands: usize,
    ) -> Result<Self, BlobError> {
        if !matches!(bands, 4 | 5) {
            return Err(BlobError::Corrupt);
        }
        let step = body.checked_mul(windows).ok_or(BlobError::TooLarge)?;
        Ok(Self {
            rate,
            body,
            step,
            bands,
            layout: None,
            windows: BTreeMap::new(),
        })
    }

    /// Whether a range in `layout` fits the pass: it has channels and matches a fixed layout.
    pub(crate) fn accepts(&self, layout: ChannelLayout) -> bool {
        layout.channels() > 0 && self.layout.is_none_or(|fixed| fixed == layout)
    }

    pub(crate) fn active_bounds(
        &self,
        extent: Option<u64>,
    ) -> Result<Option<ActiveBounds>, BlobError> {
        let threshold = 10.0_f64.powf(f64::from(consts::ACTIVE_THRESHOLD_DBFS) / 10.0);
        let span = self
            .windows
            .iter()
            .filter(|(_, (_, mean))| mean[0] > threshold)
            .map(|(&at, (frames, _))| {
                let end = at + u64::from(*frames);
                at..extent.map_or(end, |extent| end.min(extent))
            })
            .filter(|span| span.start < span.end)
            .reduce(|first, next| first.start.min(next.start)..first.end.max(next.end));
        span.map(|span| ActiveBounds::new(span.start, span.end - 1, consts::ACTIVE_THRESHOLD_DBFS))
            .transpose()
    }

    /// Fix the pass layout once a range in it was admitted.
    pub(crate) fn latch(&mut self, layout: ChannelLayout) {
        self.layout.get_or_insert(layout);
    }

    /// Record a window of a natively measured layout; others stay uncovered.
    pub(crate) fn record(&mut self, span: Range<u64>, power: BandPower) {
        if !self.layout.is_some_and(EnergyMap::measures) {
            return;
        }
        let mean = power.mean_square();
        let mean = std::array::from_fn(|channel| 0.5 * (mean[0][channel] + mean[1][channel]));
        self.windows
            .insert(span.start, (power.frames().get(), mean));
    }

    pub(crate) fn restore(&mut self, resume: EnergyResume) -> Result<(), BlobError> {
        if resume.body != self.body || resume.step != self.step || resume.bands != self.bands {
            return Err(BlobError::Corrupt);
        }
        self.layout = resume.layout;
        self.windows = resume
            .windows
            .into_iter()
            .map(|(at, frames, mean)| (at, (frames, mean)))
            .collect();
        Ok(())
    }

    pub(crate) fn snapshot(&self, extent: Option<u64>) -> Result<EnergyMap, BlobError> {
        let end = extent.unwrap_or_else(|| {
            self.windows
                .last_key_value()
                .map_or(0, |(start, (frames, _))| start + u64::from(*frames))
        });
        let step = u64::from(self.step.get());
        let count = usize::try_from(end.div_ceil(step)).map_err(|_| BlobError::TooLarge)?;
        if count > consts::MAX_DECODED_ANALYSIS_BYTES / EnergyMap::CHANNELS {
            return Err(BlobError::TooLarge);
        }
        let mut values = vec![[0; EnergyMap::CHANNELS]; count];
        let mut coverage = RangeSet::new();
        for (index, value) in values.iter_mut().enumerate() {
            let start = u64::try_from(index).map_err(|_| BlobError::TooLarge)? * step;
            let stop = (start + step).min(end);
            let mut sum = [0.0; EnergyMap::CHANNELS];
            let mut measured = 0_u64;
            for (&at, (frames, mean)) in self.windows.range(start..stop) {
                let to = (at + u64::from(*frames)).min(stop);
                let frames = to - at;
                coverage.insert(at..to);
                measured += frames;
                for (target, mean) in sum.iter_mut().zip(mean) {
                    *target += mean * frames.to_f64().ok_or(BlobError::Corrupt)?;
                }
            }
            if measured == 0 {
                continue;
            }
            for (target, sum) in value.iter_mut().zip(sum).take(self.bands + 1) {
                let power = sum / measured.to_f64().ok_or(BlobError::Corrupt)?;
                let db = (10.0 * power.max(1e-12).log10()).clamp(-72.0, 0.0);
                *target = (255.0 * (db + 72.0) / 72.0)
                    .round()
                    .to_u8()
                    .ok_or(BlobError::Corrupt)?;
            }
        }
        EnergyMap::new(
            self.rate,
            self.layout,
            self.bands,
            self.step,
            -72.0..0.0,
            values,
            coverage,
        )
    }

    pub(crate) fn write_resume(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        write_layout(&mut writer, self.layout);
        writer.write_u8(u8::try_from(self.bands).unwrap_or(u8::MAX));
        writer.write_u32(self.body.get());
        writer.write_u32(self.step.get());
        writer.write_len(self.windows.len());
        for (at, (frames, mean)) in &self.windows {
            writer.write_u64(*at);
            writer.write_u32(*frames);
            for value in &mean[..=self.bands] {
                writer.write_f64(*value);
            }
        }
        bytes
    }
}
