use std::sync::atomic::AtomicU64;

use kithara_bufpool::{PoolKey, PoolRegion, SampleBuffer};
use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, FrameCount, SignalError};
use kithara_stream::{BoxedEventSink, PendingReason};

use crate::{
    PcmOrigin,
    codec::{FrameBuffer, FrameCodec},
    demuxer::{Demuxer, Frame},
    error::DecodeResult,
    traits::DecoderChunkOutcome,
};

/// Frames the decoder drops from the head of its decoded signal, counted as they are
/// dropped rather than declared up front.
///
/// `supplied` converts the packet duration to the output sample rate. It
/// already matches the output domain. For an SBR codec (1024 core frames,
/// 2048 output frames), compare against 2048.
#[derive(Clone, Copy, Debug, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct HeadStrip {
    pub(super) settled: bool,
    #[field(get, vis = "pub(super)", copy)]
    pub(super) frames: u64,
}

#[derive(Clone, Copy)]
pub(super) enum SeekTrim {
    Nearest(Duration),
    Prefix(Duration),
}

pub(crate) trait PacketBuffer: FrameBuffer + Sized {
    type Key: PoolKey<Buffer = Self>;
    type Chunk;

    fn finish(self, meta: AudioChunkInfo, frames: u32, pts: Duration) -> DecodeResult<Self::Chunk>;
}

impl PacketBuffer for SampleBuffer {
    type Key = f32;
    type Chunk = AudioChunk;

    fn finish(
        mut self,
        meta: AudioChunkInfo,
        frames: u32,
        _: Duration,
    ) -> DecodeResult<AudioChunk> {
        if frames > meta.frames {
            let samples = |n| meta.spec.sample_count(FrameCount::new(n));
            let start = samples(usize::try_from(frames - meta.frames)?)?.get();
            let end = samples(usize::try_from(frames)?)?.get();
            if end > self.len() {
                return Err(SignalError::Shape {
                    expected_samples: end,
                    actual_samples: self.len(),
                }
                .into());
            }
            self.copy_within(start..end, 0);
            self.truncate(end - start);
        }
        Ok(AudioChunk::new(meta, self))
    }
}

/// Generic decoder built by composition: a [`Demuxer`] feeds raw frames
/// into a [`FrameCodec`] which produces PCM. One implementation, one
/// dispatch path - no per-backend duplication.
pub(crate) struct ComposedDecoder<D: Demuxer, C: FrameCodec<B>, S, B: PacketBuffer = SampleBuffer> {
    pub(super) spec: AudioSpec,
    pub(super) source_revision: u64,
    pub(super) variant_index: Option<usize>,
    pub(super) encoder_delay: Option<crate::delay::EncoderDelay>,
    pub(super) codec: C,
    pub(super) demuxer: D,
    pub(super) head_strip: HeadStrip,
    pub(super) byte_len_handle: Option<Arc<AtomicU64>>,
    pub(super) origin: PcmOriginState,
    pub(super) hooks: Option<BoxedEventSink>,
    pub(super) output: Option<DecodeResult<B>>,
    /// When `Some`, frames whose decode-time end is `<= target` are
    /// dropped before the next chunk is emitted. Cleared after the
    /// first frame past the target is consumed. The intent selects nearest
    /// PCM for ordinary seeks or preserves a native prefix for rendering.
    pub(super) pending_seek_target: Option<SeekTrim>,
    pub(super) pools: PoolRegion<S>,
    pub(super) prefill: Prefill<B::Chunk>,
    pub(super) past_eof: bool,
    /// The `(timestamp, frame)` the decoded PCM timeline is anchored at.
    /// `None` after open and every seek: the next emitted chunk anchors it on
    /// its packet time. A contiguous chunk is stamped from the anchor, not from
    /// its packet time, which a container can round to a coarser timescale.
    pub(super) timeline: Option<(Duration, u64)>,
    pub(super) zero_frame_count: u32,
    /// Cumulative frame counter. Anchored to `landed_at` on seek (so the
    /// next chunk's `frame_offset / sample_rate ~= timestamp`) and
    /// incremented by `decoded.frames` per emitted chunk. Tracking it
    /// cumulatively avoids the precision loss that sneaks in if every
    /// chunk recomputes `floor(pts * sample_rate)` from a `Duration`
    /// nanosecond value.
    pub(super) frame_offset: u64,
    pub(super) timeline_gap_frames: u64,
}

pub(crate) struct DecoderRuntime<S> {
    pub(crate) byte_len_handle: Option<Arc<AtomicU64>>,
    pub(crate) hooks: Option<BoxedEventSink>,
    pub(crate) pools: PoolRegion<S>,
}

#[derive(Clone, Copy)]
pub(super) enum PcmOriginState {
    Observing(Option<Duration>),
    Captured(PcmOrigin),
    Sealed,
}

pub(super) enum Prefill<C> {
    Seeking(PendingReason),
    Needed,
    Buffered(DecodeResult<DecoderChunkOutcome<C>>),
    Complete,
}

impl PcmOriginState {
    pub(super) const fn observe_packet(&mut self, frame: Option<Frame<'_>>, at_eof: bool) {
        if !at_eof
            && let Some(frame) = frame
            && let Self::Observing(packet) = self
            && packet.is_none()
        {
            *packet = Some(frame.pts);
        }
    }
}
