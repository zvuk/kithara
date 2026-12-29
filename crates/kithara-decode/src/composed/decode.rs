use std::task::Poll;

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec};
use kithara_stream::PendingReason;
use kithara_test_utils::kithara;

use super::{ComposedDecoder, HeadStrip, PcmOriginState, state::PacketBuffer};
use crate::{
    DecoderDuration, PcmOrigin,
    codec::FrameCodec,
    consts,
    demuxer::{DemuxOutcome, Demuxer, Frame, PacketMetadata},
    error::{DecodeError, DecodeResult},
    traits::DecoderChunkOutcome,
};

#[derive(Clone, Copy)]
enum Step<'frame> {
    Frame(Frame<'frame>, PacketMetadata),
    Drain(Frame<'frame>, PacketMetadata),
    Output,
    Pending(PendingReason, PacketMetadata),
    Unpublished,
    Eof,
}

struct DecodedFrame<B> {
    duration: Duration,
    pts: Duration,
    metadata: PacketMetadata,
    buf: B,
    frames: u32,
}

fn pending_after_progress<C>(
    reason: PendingReason,
    advanced: bool,
    metadata: PacketMetadata,
    decoded_end: u64,
) -> DecoderChunkOutcome<C> {
    match (advanced, reason) {
        (true, PendingReason::Retry) => DecoderChunkOutcome::Advanced,
        (_, reason) => {
            kithara::probe_event!(
                decoder_input_pending,
                input_segment = metadata.segment_index,
                decoded_end = decoded_end,
                waiting_for_input = matches!(reason, PendingReason::NotReady(_))
            );
            DecoderChunkOutcome::Pending(reason)
        }
    }
}

impl HeadStrip {
    const fn record(&mut self, supplied: u64, emitted: u64) {
        if self.settled || supplied == 0 {
            return;
        }
        if emitted >= supplied {
            self.settled = true;
            return;
        }
        self.frames = self.frames.saturating_add(supplied - emitted);
    }
}

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    fn decode_frame(
        codec: &mut C,
        origin: &mut PcmOriginState,
        output: &mut Option<DecodeResult<B>>,
        step: Step<'_>,
    ) -> DecodeResult<Option<DecodedFrame<B>>> {
        let (frame, mut packet, at_eof) = match step {
            Step::Frame(frame, packet) => (Some(frame), packet, false),
            Step::Drain(frame, packet) => (Some(frame), packet, true),
            Step::Output => (None, PacketMetadata::default(), false),
            Step::Pending(..) | Step::Unpublished | Step::Eof => unreachable!(),
        };
        origin.observe_packet(frame, at_eof);
        let mut buf = output.take().ok_or(DecodeError::InvalidData {
            detail: "decoder output was not prepared",
        })??;
        if let Some(frame) = frame {
            packet.source_bytes = u64::try_from(frame.data.len()).unwrap_or(u64::MAX);
        }
        let result = match frame {
            Some(frame) => codec.decode_frame(frame, packet, &mut buf),
            None => codec.take_output(&mut buf),
        };
        let decoded = match result {
            Ok(decoded) => decoded,
            Err(error) => {
                *output = Some(Ok(buf));
                return Err(error);
            }
        };
        let frames = decoded.frames;
        if at_eof && frames == 0 {
            *output = Some(Ok(buf));
            return Ok(None);
        }
        let pts = match frame {
            Some(frame) => frame.pts,
            None => codec.decoded_pts().ok_or(DecodeError::InvalidData {
                detail: "buffered codec output has no presentation timestamp",
            })?,
        };
        let duration = frame.map_or_else(
            || codec.spec().duration_for(u64::from(frames)),
            |frame| Ok(frame.duration),
        )?;
        Ok(Some(DecodedFrame {
            buf,
            frames,
            pts,
            duration,
            metadata: decoded.metadata,
        }))
    }

    pub(super) fn decode_prepared(&mut self) -> DecodeResult<DecoderChunkOutcome<B::Chunk>> {
        let output = self.output.take().ok_or(DecodeError::InvalidData {
            detail: "decoder output was not prepared",
        })??;
        self.output = Some(Ok(output));
        self.next_chunk_inner()
    }

    #[kithara::hang_watchdog]
    fn next_chunk_inner(&mut self) -> DecodeResult<DecoderChunkOutcome<B::Chunk>> {
        let mut advanced = false;
        loop {
            hang_tick!();
            let step =
                Self::pull_frame(&mut self.demuxer, &self.codec, self.spec, self.frame_offset)?;
            let step = match step {
                Step::Pending(reason, packet) => {
                    return Ok(pending_after_progress(
                        reason,
                        advanced,
                        packet,
                        self.frame_offset,
                    ));
                }
                Step::Unpublished => return Ok(DecoderChunkOutcome::Advanced),
                Step::Eof => return Ok(DecoderChunkOutcome::Eof),
                step => step,
            };
            hang_reset!();
            let Some(decoded) =
                Self::decode_frame(&mut self.codec, &mut self.origin, &mut self.output, step)?
            else {
                return Ok(DecoderChunkOutcome::Eof);
            };
            advanced = true;
            if let Some(outcome) = self.trim_and_budget(decoded)? {
                return Ok(outcome);
            }
        }
    }

    fn pull_frame<'a>(
        demuxer: &'a mut D,
        codec: &C,
        spec: AudioSpec,
        frame_offset: u64,
    ) -> DecodeResult<Step<'a>> {
        let needs_eof_drain = codec.needs_eof_drain(demuxer.track_info().sample_rate);
        if codec.has_output() {
            return Ok(Step::Output);
        }
        let Poll::Ready((outcome, metadata)) = demuxer.next_packet_prepared()? else {
            return Ok(Step::Unpublished);
        };
        Ok(match outcome {
            DemuxOutcome::Frame(frame) => Step::Frame(frame, metadata),
            DemuxOutcome::Pending(reason) => Step::Pending(reason, metadata),
            DemuxOutcome::Eof if !needs_eof_drain => Step::Eof,
            DemuxOutcome::Eof => Step::Drain(
                Frame {
                    data: &[],
                    packet_desc: &[],
                    duration: Duration::ZERO,
                    pts: spec.duration_for(frame_offset)?,
                },
                metadata,
            ),
        })
    }

    /// A head-trimmed packet keeps its end time, so the missing prefix precedes its PCM. Duration
    /// rounding can leave the frame's end past the target even when the packet is fully pre-target
    /// in sample space.
    fn trim_and_budget(
        &mut self,
        decoded: DecodedFrame<B>,
    ) -> DecodeResult<Option<DecoderChunkOutcome<B::Chunk>>> {
        let DecodedFrame {
            buf,
            mut frames,
            pts,
            duration,
            metadata,
        } = decoded;
        let frame_end = pts.saturating_add(duration);
        let prior_head_strip = self.head_strip.frames();
        let decoded_pts = self.codec.decoded_pts();
        if decoded_pts.is_none() {
            self.head_strip.record(
                self.spec.frame_at(duration).unwrap_or(u64::MAX),
                u64::from(frames),
            );
        }
        let zero_frame_budget_reached = if frames == 0 {
            self.zero_frame_count = self.zero_frame_count.saturating_add(1);
            self.zero_frame_count >= consts::ZERO_FRAME_BUDGET
        } else {
            self.zero_frame_count = 0;
            false
        };
        let mut chunk_pts = self.chunk_pts(pts, frames, decoded_pts, prior_head_strip);
        let original = (frames, chunk_pts);
        let trimmed = self.trim_seek_chunk(&mut frames, &mut chunk_pts, frame_end)?;
        if trimmed || frames == 0 {
            self.output = Some(Ok(buf));
            return Ok(zero_frame_budget_reached.then_some(DecoderChunkOutcome::Advanced));
        }
        let meta = self.build_metadata(frames, chunk_pts, metadata);
        let chunk = buf.finish(meta, original.0, original.1)?;
        Ok(Some(DecoderChunkOutcome::Chunk(Box::new(chunk))))
    }
}

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    #[kithara::probe(timestamp, frames)]
    fn build_metadata(
        &mut self,
        frames: u32,
        timestamp: Duration,
        packet: PacketMetadata,
    ) -> AudioChunkInfo {
        if let PcmOriginState::Observing(packet) = self.origin {
            self.origin = packet.map_or(PcmOriginState::Sealed, |packet| {
                PcmOriginState::Captured(PcmOrigin::new(timestamp, timestamp.min(packet)))
            });
        }
        let live_spec = self.codec.spec();
        self.spec = live_spec;

        let elapsed = |frame: u64, anchor: u64| {
            live_spec
                .duration_for(frame)
                .unwrap_or(Duration::MAX)
                .saturating_sub(live_spec.duration_for(anchor).unwrap_or(Duration::MAX))
        };
        let timestamp_frame = live_spec.frame_at(timestamp).unwrap_or(u64::MAX);
        let (anchor, anchor_frame) = match self.timeline {
            Some((anchor, anchor_frame))
                if timestamp_frame <= self.frame_offset
                    || timestamp.saturating_sub(
                        anchor.saturating_add(elapsed(self.frame_offset, anchor_frame)),
                    ) <= self.demuxer.track_info().packet_tick =>
            {
                (anchor, anchor_frame)
            }
            Some(_) => {
                self.timeline_gap_frames = self
                    .timeline_gap_frames
                    .saturating_add(timestamp_frame.saturating_sub(self.frame_offset));
                self.frame_offset = timestamp_frame;
                (timestamp, timestamp_frame)
            }
            None => {
                self.frame_offset = timestamp_frame;
                (timestamp, timestamp_frame)
            }
        };
        self.timeline = Some((anchor, anchor_frame));
        let frame_offset = self.frame_offset;
        self.frame_offset = self.frame_offset.saturating_add(u64::from(frames));
        let timestamp = anchor.saturating_add(elapsed(frame_offset, anchor_frame));

        let chunk_secs = f64::from(frames) / f64::from(live_spec.sample_rate.get());
        let frame_duration = Duration::from_secs_f64(chunk_secs);
        let end_timestamp = timestamp.saturating_add(frame_duration);

        AudioChunkInfo {
            end_timestamp,
            timestamp,
            media_origin: self.source_media_origin(),
            frames,
            frame_offset,
            source_bytes: packet.source_bytes,
            segment_index: packet.segment_index,
            source_byte_offset: None,
            variant_index: packet.variant_index.or(self.variant_index),
            source_revision: self.source_revision,
            spec: live_spec,
            render_revision: 0,
            mapping_revision: None,
            ..AudioChunkInfo::default()
        }
    }

    fn chunk_pts(
        &self,
        frame_pts: Duration,
        frames: u32,
        decoded_pts: Option<Duration>,
        prior_head_strip: u64,
    ) -> Duration {
        if frames == 0 {
            frame_pts
        } else if let Some(decoded_pts) = decoded_pts {
            decoded_pts
        } else {
            let stripped = self.head_strip.frames().saturating_sub(prior_head_strip);
            frame_pts.saturating_add(
                self.codec
                    .spec()
                    .duration_for(stripped)
                    .unwrap_or(Duration::MAX),
            )
        }
    }

    pub(super) fn duration(&self) -> Option<DecoderDuration> {
        match self.demuxer.duration()? {
            DecoderDuration::MediaEnd(end) => {
                let (previous, resolved) = self.edit_projection()?;
                Some(DecoderDuration::MediaEnd(
                    end.checked_add(previous)?.checked_sub(resolved)?,
                ))
            }
            raw @ DecoderDuration::RawLength(_) => Some(raw),
        }
    }

    pub(super) fn initial_pcm_origin(&self) -> Option<PcmOrigin> {
        match self.origin {
            PcmOriginState::Captured(origin) => Some(origin),
            PcmOriginState::Observing(_) | PcmOriginState::Sealed => None,
        }
    }
}
