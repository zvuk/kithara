use std::{
    num::{NonZeroU32, NonZeroU64, NonZeroU128},
    ops::Range,
};

use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;

use crate::{AudioSpec, ChannelLayout, SegmentId, SourceSpan};

/// Position and provenance facts for one decoded-audio chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioChunkInfo {
    /// Decoded-audio format.
    pub spec: AudioSpec,
    /// Raw decoded-source position after this chunk's frames have played out.
    pub end_timestamp: Duration,
    /// Raw decoded-source position of the first frame in this chunk.
    pub timestamp: Duration,
    /// Raw decoded-source coordinate of content zero: track-media zero past the codec's leading frames, so every variant of one stream shares it.
    pub media_origin: Option<Duration>,
    /// Audio-owned logical media endpoint for this source revision, when known.
    pub media_end: Option<Duration>,
    /// Original visible position in this chunk's raw source clock, when known.
    pub visible_origin: Option<Duration>,
    /// Audio-owned raw source-coordinate discontinuity represented by this chunk.
    pub source_revision: u64,
    /// Exact decoded-source mapping of this physical output interval.
    pub source_span: Option<SourceSpan>,
    /// Opaque immutable source/output mapping revision, absent for unmapped PCM.
    pub mapping_revision: Option<NonZeroU64>,
    /// Opaque source segment index reported by the decoder, when available.
    pub segment_index: Option<u32>,
    /// Absolute byte offset reported by the decoder when available.
    pub source_byte_offset: Option<u64>,
    /// Opaque source variant index reported by the decoder, when available.
    pub variant_index: Option<usize>,
    /// Number of interleaved audio frames represented by this chunk.
    pub frames: u32,
    /// Lane segment represented by this chunk.
    pub segment: SegmentId,
    /// First frame of this chunk on the segment's lane timeline.
    pub lane_frame: u64,
    /// Whether this chunk ends the track.
    pub end_of_track: bool,
    /// Absolute frame offset from the start of the track.
    pub frame_offset: u64,
    /// Opaque producer render revision represented by this chunk.
    pub render_revision: u64,
    /// Source bytes that produced this chunk, or zero when unknown.
    pub source_bytes: u64,
}

impl AudioChunkInfo {
    /// The decoded source frames this chunk carries, `[start, end)`.
    ///
    /// Read from the chunk's own metadata so spans ignore arrival order.
    /// `frame_offset` is track-absolute and rewrites to the landed frame on seek.
    #[must_use]
    pub const fn frame_range(&self) -> Range<u64> {
        self.frame_offset..self.frame_offset.saturating_add(self.frames as u64)
    }

    /// Exact raw source geometry of this physical PCM interval.
    ///
    /// Existing mappings are preserved. Invalid or overflowing native clocks return `None`.
    #[must_use]
    pub fn source_geometry(&self) -> Option<SourceSpan> {
        if let Some(span) = self.source_span {
            return Some(span);
        }
        let frames = u64::from(self.frames);
        self.frame_offset.checked_add(frames)?;
        let rate = u128::from(self.spec.sample_rate.get());
        let phase = u128::from(self.frame_offset)
            .checked_mul(crate::consts::NANOS_PER_SECOND)?
            .checked_rem(rate)?;
        let numerator = self
            .timestamp
            .as_nanos()
            .checked_mul(rate)?
            .checked_add(phase)?;
        Some(
            SourceSpan::try_from((
                numerator,
                crate::consts::NANOS_PER_SECOND,
                NonZeroU128::new(crate::consts::NANOS_PER_SECOND)?,
                self.spec.sample_rate,
                frames,
            ))
            .ok()?
            .with_render_revision(self.render_revision)
            .with_mapping_revision(self.mapping_revision),
        )
    }
}

impl Default for AudioChunkInfo {
    fn default() -> Self {
        const PLACEHOLDER_RATE: NonZeroU32 = match NonZeroU32::new(48_000) {
            Some(rate) => rate,
            None => unreachable!(),
        };

        Self {
            spec: AudioSpec::new(ChannelLayout::unspecified(0), PLACEHOLDER_RATE),
            end_timestamp: Duration::ZERO,
            timestamp: Duration::ZERO,
            media_origin: None,
            media_end: None,
            visible_origin: None,
            source_revision: 0,
            source_span: None,
            segment_index: None,
            source_byte_offset: None,
            variant_index: None,
            frames: 0,
            segment: SegmentId::FIRST,
            lane_frame: 0,
            end_of_track: false,
            render_revision: 0,
            mapping_revision: None,
            frame_offset: 0,
            source_bytes: 0,
        }
    }
}

/// One owning chunk of interleaved decoded samples and timeline information.
#[derive(Debug)]
pub struct AudioChunk {
    pub meta: AudioChunkInfo,
    pub samples: SampleBuffer,
}

impl AudioChunk {
    #[must_use]
    pub const fn new(meta: AudioChunkInfo, samples: SampleBuffer) -> Self {
        Self { meta, samples }
    }

    /// Number of complete audio frames in this chunk.
    #[must_use]
    pub fn frames(&self) -> usize {
        let channels = self.meta.spec.channels() as usize;
        self.samples.len().checked_div(channels).unwrap_or(0)
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.meta.spec
    }

    /// Drop leading frames and advance timeline metadata without mutating on failure.
    pub fn trim_start(&mut self, drop_frames: usize) -> Option<()> {
        let channels = usize::from(self.meta.spec.channels().max(1));
        let len = self.samples.len();
        let drop_samples = drop_frames.checked_mul(channels)?;
        if drop_samples > len {
            return None;
        }
        let meta = self.meta.trimmed(len / channels, drop_frames)?;
        self.samples.copy_within(drop_samples..len, 0);
        self.samples.truncate(len - drop_samples);
        self.meta = meta;
        Some(())
    }
}

impl AudioChunkInfo {
    pub(super) fn trimmed(self, total_frames: usize, drop_frames: usize) -> Option<Self> {
        if drop_frames > total_frames {
            return None;
        }
        let total_frames = u64::try_from(total_frames).ok()?;
        let drop_frames = u64::try_from(drop_frames).ok()?;
        let frame_offset = self.frame_offset.checked_add(drop_frames)?;
        let lane_frame = self.lane_frame.checked_add(drop_frames)?;
        let (source_span, timestamp, end_timestamp) = if let Some(span) = self.source_span {
            let (span, timestamp, end_timestamp) =
                trim_mapped_timeline(span, drop_frames, total_frames, self.frames)?;
            (Some(span), timestamp, end_timestamp)
        } else {
            let timestamp = trim_unmapped_timestamp(
                self.spec,
                self.timestamp,
                self.frame_offset,
                frame_offset,
            )?;
            (None, timestamp, self.end_timestamp)
        };
        Some(Self {
            lane_frame,
            frame_offset,
            timestamp,
            end_timestamp,
            source_span,
            frames: u32::try_from(total_frames - drop_frames).ok()?,
            ..self
        })
    }
}

fn trim_mapped_timeline(
    span: SourceSpan,
    drop_frames: u64,
    total_frames: u64,
    expected_frames: u32,
) -> Option<(SourceSpan, Duration, Duration)> {
    if span.output_frames() != total_frames || u64::from(expected_frames) != total_frames {
        return None;
    }
    let span = span.for_output_range(drop_frames..total_frames)?;
    let timestamp = span.position_at(0)?;
    let end_timestamp = span.position_at(span.output_frames())?;
    Some((span, timestamp, end_timestamp))
}

fn trim_unmapped_timestamp(
    spec: AudioSpec,
    timestamp: Duration,
    original_offset: u64,
    new_offset: u64,
) -> Option<Duration> {
    let original = spec.duration_for(original_offset).ok()?;
    let elapsed = spec.duration_for(new_offset).ok()?.checked_sub(original)?;
    timestamp.checked_add(elapsed)
}

impl AsRef<[f32]> for AudioChunk {
    fn as_ref(&self) -> &[f32] {
        &self.samples
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_core_test_fixtures::silence_pcm;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{Pools, pools, sample_buffer};

    fn audio_spec(channels: u16, sample_rate: u32) -> AudioSpec {
        AudioSpec::new(
            ChannelLayout::unspecified(channels),
            NonZeroU32::new(sample_rate).expect("test rate must be non-zero"),
        )
    }

    fn chunk(pools: &Pools, spec: AudioSpec, samples: &[f32]) -> AudioChunk {
        AudioChunk::new(
            AudioChunkInfo {
                spec,
                ..Default::default()
            },
            sample_buffer(pools, samples),
        )
    }

    #[kithara::test]
    #[case(44_100, 2, "44100 Hz, 2 channels")]
    #[case(48_000, 1, "48000 Hz, 1 channels")]
    fn audio_spec_display(#[case] sample_rate: u32, #[case] channels: u16, #[case] expected: &str) {
        assert_eq!(audio_spec(channels, sample_rate).to_string(), expected);
    }

    #[kithara::test]
    fn chunk_reports_complete_frames() {
        let silence_pcm = silence_pcm();
        let pools = pools();
        assert_eq!(
            chunk(&pools, audio_spec(2, 44_100), &silence_pcm).frames(),
            3
        );
    }

    #[kithara::test]
    fn zero_channels_report_no_frames() {
        let silence_pcm = silence_pcm();
        let pools = pools();
        assert_eq!(
            chunk(&pools, audio_spec(0, 44_100), &silence_pcm[..4]).frames(),
            0
        );
    }

    #[kithara::test]
    fn metadata_default_preserves_placeholder_contract() {
        let info = AudioChunkInfo::default();
        assert_eq!(info.spec.sample_rate.get(), 48_000);
        assert_eq!(info.spec.channels(), 0);
        assert_eq!(info.frame_offset, 0);
        assert_eq!(info.timestamp, Duration::ZERO);
        assert_eq!(info.media_end, None);
    }

    #[kithara::test]
    fn trim_start_advances_unmapped_chunk() {
        let pools = pools();
        let spec = audio_spec(2, 48_000);
        let samples = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let mut chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                end_timestamp: spec.duration_for(14).expect("end"),
                timestamp: spec.duration_for(10).expect("start"),
                frames: 4,
                frame_offset: 10,
                ..AudioChunkInfo::default()
            },
            sample_buffer(&pools, &samples),
        );
        assert_eq!(chunk.trim_start(1), Some(()));
        assert_eq!(chunk.samples.as_ref(), &samples[2..]);
        assert_eq!(chunk.meta.frame_offset, 11);
        assert_eq!(chunk.meta.frames, 3);
        assert_eq!(
            chunk.meta.timestamp,
            spec.duration_for(11).expect("trimmed")
        );
        assert_eq!(
            chunk.meta.end_timestamp,
            spec.duration_for(14).expect("end")
        );
        assert_eq!(chunk.meta.source_span, None);
    }

    #[kithara::test]
    fn trim_start_slices_mapped_chunk() {
        let pools = pools();
        let spec = audio_spec(2, 48_000);
        let samples = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0];
        let span = SourceSpan::new(0, 4, spec.sample_rate, 4).expect("span");
        let mut chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                end_timestamp: span.position_at(4).expect("end"),
                source_span: Some(span),
                frames: 4,
                ..AudioChunkInfo::default()
            },
            sample_buffer(&pools, &samples),
        );
        assert_eq!(chunk.trim_start(1), Some(()));
        assert_eq!(chunk.samples.as_ref(), &samples[2..]);
        assert_eq!(chunk.meta.frame_offset, 1);
        assert_eq!(chunk.meta.frames, 3);
        assert_eq!(chunk.meta.timestamp, span.position_at(1).expect("start"));
        assert_eq!(chunk.meta.end_timestamp, span.position_at(4).expect("end"));
        assert_eq!(chunk.meta.source_span, span.for_output_range(1..4));
    }

    #[kithara::test]
    fn trim_start_rejects_without_mutating() {
        let pools = pools();
        let spec = audio_spec(2, 48_000);
        let samples = [0.0, 1.0, 2.0, 3.0];
        let span = SourceSpan::new(0, 2, spec.sample_rate, 2).expect("span");
        let mut chunk = AudioChunk::new(
            AudioChunkInfo {
                spec,
                end_timestamp: Duration::from_millis(2),
                timestamp: Duration::from_millis(1),
                source_span: Some(span),
                frames: 2,
                frame_offset: 7,
                ..AudioChunkInfo::default()
            },
            sample_buffer(&pools, &samples),
        );
        let before = (
            chunk.samples.to_vec(),
            chunk.meta.frame_offset,
            chunk.meta.frames,
            chunk.meta.timestamp,
            chunk.meta.end_timestamp,
            chunk.meta.source_span,
        );
        assert_eq!(chunk.trim_start(3), None);
        assert_eq!(chunk.samples.as_ref(), before.0.as_slice());
        assert_eq!(chunk.meta.frame_offset, before.1);
        assert_eq!(chunk.meta.frames, before.2);
        assert_eq!(chunk.meta.timestamp, before.3);
        assert_eq!(chunk.meta.end_timestamp, before.4);
        assert_eq!(chunk.meta.source_span, before.5);
        chunk.meta.frames = 1;
        assert_eq!(chunk.trim_start(1), None);
        assert_eq!(chunk.samples.as_ref(), before.0.as_slice());
        assert_eq!(chunk.meta.frames, 1);
        assert_eq!(chunk.meta.source_span, before.5);
    }
}
