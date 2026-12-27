use std::{collections::VecDeque, num::NonZeroU32};

use kithara_signal::ChannelLayout;
use num_traits::ToPrimitive;

use super::oversample::{CENTER, LOOKAHEAD, Oversampler, TAPS};
use crate::{BlobError, LocalPeakRms, LocalPeakRmsBlock, progress::LocalResume};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct LocalStream {
    #[field(get = capture, vis = "pub(super)")]
    state: LocalResume,
    rate: NonZeroU32,
}

impl LocalStream {
    pub(super) fn new(rate: NonZeroU32) -> Self {
        Self {
            state: LocalResume {
                origin: None,
                next: 0,
                output: 0,
                history: VecDeque::new(),
                blocks: Vec::new(),
                frames: 0,
                peak: 0.0,
                sum: 0.0,
            },
            rate,
        }
    }

    pub(super) fn set_origin(&mut self, origin: u64, skip_to: Option<u64>) {
        self.state.origin = Some(origin);
        if let Some(start) = skip_to {
            self.state.next = start;
        }
    }

    delegate::delegate! {
        to self.state {
            #[field]
            pub(super) fn origin(&self) -> Option<u64>;
            #[field(next)]
            pub(super) fn cursor(&self) -> u64;
        }
    }

    pub(super) fn push(
        &mut self,
        pcm: &[f32],
        at: u64,
        layout: ChannelLayout,
        filter: &Oversampler,
    ) -> Result<(), BlobError> {
        let Some((origin, channels, pcm)) = self.checked_window(pcm, at, layout)? else {
            return Ok(());
        };
        for frame in pcm.chunks_exact(channels) {
            self.state.next = self.state.next.checked_add(1).ok_or(BlobError::TooLarge)?;
            if self.state.next <= origin {
                continue;
            }
            self.state.history.extend(frame);
            while self.state.history.len() > TAPS * channels {
                self.state.history.pop_front();
            }
            self.drain(filter, channels, false)?;
        }
        Ok(())
    }

    fn checked_window<'a>(
        &self,
        pcm: &'a [f32],
        at: u64,
        layout: ChannelLayout,
    ) -> Result<Option<(u64, usize, &'a [f32])>, BlobError> {
        let origin = self.state.origin.ok_or(BlobError::Corrupt)?;
        let channels = usize::from(layout.channels());
        if channels == 0
            || !pcm.len().is_multiple_of(channels)
            || pcm.iter().any(|x| !x.is_finite())
        {
            return Err(BlobError::Corrupt);
        }
        let frames = u64::try_from(pcm.len() / channels).map_err(|_| BlobError::TooLarge)?;
        let end = at.checked_add(frames).ok_or(BlobError::TooLarge)?;
        if end > crate::consts::LOCAL_MAX_SOURCE_FRAMES {
            return Err(BlobError::TooLarge);
        }
        if at > self.state.next {
            return Err(BlobError::Corrupt);
        }
        if end <= self.state.next {
            return Ok(None);
        }
        let skip = usize::try_from(self.state.next - at).map_err(|_| BlobError::TooLarge)?;
        let pcm = pcm
            .get(skip.checked_mul(channels).ok_or(BlobError::TooLarge)?..)
            .ok_or(BlobError::Corrupt)?;
        Ok(Some((origin, channels, pcm)))
    }

    fn drain(
        &mut self,
        filter: &Oversampler,
        channels: usize,
        tail: bool,
    ) -> Result<(), BlobError> {
        let end = self
            .state
            .next
            .saturating_sub(self.state.origin.ok_or(BlobError::Corrupt)?)
            .checked_mul(4)
            .ok_or(BlobError::TooLarge)?;
        while self.state.output < end {
            let native = self.state.output / 4;
            if !Self::output_ready(tail, native, end)? {
                break;
            }
            let phase = usize::try_from(self.state.output % 4).map_err(|_| BlobError::Corrupt)?;
            let mut frame_peak: f64 = 0.0;
            let mut power = 0.0;
            for channel in 0..channels {
                let mut samples = [0.0; TAPS];
                for (index, sample) in samples.iter_mut().enumerate() {
                    let source = i128::from(native)
                        + i128::try_from(index).map_err(|_| BlobError::TooLarge)?
                        - i128::try_from(CENTER).map_err(|_| BlobError::TooLarge)?;
                    *sample = self.sample(source, channel, channels)?;
                }
                let value = filter.sample(phase, |index| samples[index]);
                if !value.is_finite() {
                    return Err(BlobError::Corrupt);
                }
                frame_peak = frame_peak.max(value.abs());
                power += value * value;
            }
            self.state.peak = self.state.peak.max(frame_peak);
            self.state.sum += power;
            self.state.frames += 1;
            self.state.output += 1;
            self.close_span(channels)?;
        }
        Ok(())
    }

    fn output_ready(tail: bool, native: u64, end: u64) -> Result<bool, BlobError> {
        Ok(tail || native + u64::try_from(LOOKAHEAD).map_err(|_| BlobError::TooLarge)? < end / 4)
    }

    fn close_span(&mut self, channels: usize) -> Result<(), BlobError> {
        let span = u64::from(self.rate.get()) * 2;
        if self.state.output.is_multiple_of(span) {
            if self.state.frames == span {
                self.publish(channels)?;
            }
            self.reset_block();
        }
        Ok(())
    }

    fn sample(&self, mut source: i128, channel: usize, channels: usize) -> Result<f64, BlobError> {
        let content_end = self
            .state
            .next
            .saturating_sub(self.state.origin.ok_or(BlobError::Corrupt)?);
        let end = i128::from(content_end);
        if end == 0 {
            return Err(BlobError::Corrupt);
        }
        if end == 1 {
            source = 0;
        }
        while source < 0 || source >= end {
            if source < 0 {
                source = -source;
            }
            if source >= end {
                source = 2 * end - 1 - source;
            }
        }
        let source = u64::try_from(source).map_err(|_| BlobError::Corrupt)?;
        let first = content_end
            - u64::try_from(self.state.history.len() / channels)
                .map_err(|_| BlobError::TooLarge)?;
        let offset = source.checked_sub(first).ok_or(BlobError::Corrupt)?;
        let offset = usize::try_from(offset).map_err(|_| BlobError::TooLarge)? * channels + channel;
        self.state
            .history
            .get(offset)
            .map(|sample| f64::from(*sample))
            .ok_or(BlobError::Corrupt)
    }

    fn publish(&mut self, channels: usize) -> Result<(), BlobError> {
        let divisor = self.state.frames.to_f64().ok_or(BlobError::TooLarge)?
            * channels.to_f64().ok_or(BlobError::TooLarge)?;
        let block = LocalPeakRmsBlock::new(
            self.state.output - self.state.frames..self.state.output,
            self.state.peak,
            self.state.sum / divisor,
        )?;
        self.state.blocks.push(block);
        Ok(())
    }

    fn reset_block(&mut self) {
        self.state.frames = 0;
        self.state.peak = 0.0;
        self.state.sum = 0.0;
    }

    pub(super) fn snapshot(
        &self,
        layout: ChannelLayout,
        end: Option<u64>,
        filter: &Oversampler,
    ) -> Result<LocalPeakRms, BlobError> {
        let mut stream = Self {
            state: self.state.clone(),
            rate: self.rate,
        };
        if end == Some(stream.state.next) && stream.state.next > 0 {
            stream.drain(filter, usize::from(layout.channels()), true)?;
            let span = u64::from(self.rate.get()) * 2;
            let partial = stream.state.output % span;
            if partial > 0 && stream.state.frames == partial {
                stream.publish(usize::from(layout.channels()))?;
            }
        }
        let frames = self.state.next;
        LocalPeakRms::new(
            self.rate,
            layout,
            self.state.origin.ok_or(BlobError::Corrupt)?,
            frames,
            stream.state.blocks,
        )
    }

    pub(super) fn restore(
        &mut self,
        state: LocalResume,
        layout: Option<ChannelLayout>,
    ) -> Result<(), BlobError> {
        state.validate(self.rate, layout)?;
        self.state = state;
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;

    use super::{LOOKAHEAD, LocalStream, Oversampler, TAPS};

    #[kithara::test]
    fn local_peak_rms_bounds_history_and_pending_frames() {
        let mut stream = LocalStream::new(NonZeroU32::new(44_100).expect("fixed rate"));
        stream.set_origin(0, None);
        let filter = Oversampler::default();
        let pcm = [0.5; 2 * (TAPS + 1)];
        let mut capacity = None;
        for _ in 0..16 {
            stream
                .push(&pcm, stream.cursor(), ChannelLayout::STEREO, &filter)
                .expect("contiguous stereo");
            let state = stream.capture();
            assert_eq!(state.history.len(), 2 * TAPS);
            let current = state.history.capacity();
            assert_eq!(current, *capacity.get_or_insert(current));
            let pending = state.next * 4 - state.output;
            assert_eq!(pending, 4 * u64::try_from(LOOKAHEAD).expect("tap count"));
        }
    }
}
