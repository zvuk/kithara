use std::sync::atomic::Ordering;

use kithara_bufpool::{HasPool, SampleBuffer};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_stream::{PendingReason, ReaderSeekSignal};
use kithara_test_utils::kithara;

use super::{ComposedDecoder, DecoderRuntime, HeadStrip, PcmOriginState, Prefill, state::SeekTrim};
use crate::{
    InputState, PcmOrigin, PrepareWait,
    codec::FrameCodec,
    consts,
    delay::EncoderDelay,
    demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
    error::{DecodeError, DecodeResult},
    traits::{Decoder, DecoderChunkOutcome, DecoderSeekOutcome},
};

fn pending_after_progress(
    reason: PendingReason,
    advanced: bool,
    metadata: crate::demuxer::PacketMetadata,
    decoded_end: u64,
) -> DecoderChunkOutcome {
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
    /// Stops once a packet comes back whole: from there on the decoder is
    /// through its delay, and a short packet is the stream's own tail
    /// rather than more strip.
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

impl<D, C, S> ComposedDecoder<D, C, S>
where
    D: Demuxer,
    C: FrameCodec,
    S: HasPool<f32>,
{
    /// Build a decoder from a `(demuxer, codec)` pair and its runtime wiring.
    pub(crate) fn new(demuxer: D, codec: C, runtime: DecoderRuntime<S>) -> Self {
        let spec = codec.spec();
        Self {
            demuxer,
            codec,
            spec,
            encoder_delay: None,
            origin: PcmOriginState::Observing(None),
            pools: runtime.pools,
            output: None,
            prefill: Prefill::Needed,
            past_eof: false,
            byte_len_handle: runtime.byte_len_handle,
            hooks: runtime.hooks,
            frame_offset: 0,
            pending_seek_target: None,
            timeline: None,
            timeline_gap_frames: 0,
            head_strip: HeadStrip::default(),
            zero_frame_count: 0,
        }
    }

    fn apply_seek_outcome(&mut self, outcome: DemuxSeekOutcome) -> DecoderSeekOutcome {
        self.past_eof = matches!(outcome, DemuxSeekOutcome::PastEof { .. });
        self.prefill = match outcome {
            DemuxSeekOutcome::Pending(reason) => Prefill::Seeking(reason),
            DemuxSeekOutcome::Landed { .. } | DemuxSeekOutcome::PastEof { .. } => Prefill::Needed,
        };
        let outcome = match outcome {
            DemuxSeekOutcome::Pending(reason) => DecoderSeekOutcome::Pending(reason),
            DemuxSeekOutcome::Landed {
                landed_at,
                landed_byte,
                preroll,
            } => {
                self.frame_offset = self.spec.frame_at(landed_at).unwrap_or(u64::MAX);
                self.timeline = None;
                self.timeline_gap_frames = 0;
                DecoderSeekOutcome::Landed {
                    landed_byte,
                    landed_at,
                    preroll,
                    landed_frame: self.frame_offset,
                    clock: if self.codec.spec().sample_rate.get()
                        == self.demuxer.track_info().sample_rate
                    {
                        crate::LandingClock::Kept
                    } else {
                        crate::LandingClock::Restarted
                    },
                }
            }
            DemuxSeekOutcome::PastEof { duration } => {
                self.pending_seek_target = None;
                DecoderSeekOutcome::PastEof { duration }
            }
        };
        self.emit_seek_signal(&outcome);
        outcome
    }

    /// Build the output `AudioChunk` from a just-filled pool buffer plus
    /// the demuxed frame's metadata. Inlined fields (rather than taking
    /// `&Frame<'_>`) so the caller can release the demuxer borrow before
    /// invoking this — needed because `Frame<'_>` borrows into the
    /// demuxer state and would conflict with `&mut self` here.
    #[kithara::probe(timestamp, frames)]
    fn build_chunk(
        &mut self,
        buf: SampleBuffer,
        frames: u32,
        timestamp: Duration,
        packet: crate::demuxer::PacketMetadata,
    ) -> AudioChunk {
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

        let meta = AudioChunkInfo {
            end_timestamp,
            timestamp,
            media_origin: self.source_media_origin(),
            frames,
            frame_offset,
            source_bytes: packet.source_bytes,
            segment_index: packet.segment_index,
            source_byte_offset: None,
            variant_index: packet.variant_index,
            spec: live_spec,
            render_revision: 0,
            mapping_revision: None,
            ..AudioChunkInfo::default()
        };
        AudioChunk::new(meta, buf)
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

    fn decode_prepared(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        let output = self.output.take().ok_or(DecodeError::InvalidData {
            detail: "decoder output was not prepared",
        })??;
        self.output = Some(Ok(output));
        self.next_chunk_inner()
    }

    fn emit_chunk_signal(&mut self, outcome: &DecoderChunkOutcome) {
        let Some(signal) = outcome.reader_signal() else {
            return;
        };
        if let Some(hooks) = self.hooks.as_mut() {
            hooks.on_chunk(signal);
        }
    }

    fn emit_seek_signal(&mut self, outcome: &DecoderSeekOutcome) {
        let signal = match outcome {
            DecoderSeekOutcome::Pending(_) => return,
            DecoderSeekOutcome::Landed {
                landed_byte,
                preroll,
                ..
            } => ReaderSeekSignal::Landed {
                landed_byte: *landed_byte,
                preroll: *preroll,
            },
            DecoderSeekOutcome::PastEof { .. } => ReaderSeekSignal::PastEof,
        };
        if let Some(hooks) = self.hooks.as_mut() {
            hooks.on_seek(signal);
        }
    }

    /// A head-trimmed packet keeps its end time, so the missing prefix precedes its PCM. Duration
    /// rounding can leave the frame's end past the target even when the packet is fully pre-target
    /// in sample space.
    #[kithara::hang_watchdog]
    fn next_chunk_inner(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        let mut advanced = false;
        loop {
            hang_tick!();
            let mut at_eof = false;
            let needs_eof_drain = self
                .codec
                .needs_eof_drain(self.demuxer.track_info().sample_rate);
            let mut packet = crate::demuxer::PacketMetadata::default();
            let frame = if self.codec.has_output() {
                None
            } else {
                let (outcome, metadata) = self.demuxer.next_packet_prepared()?;
                packet = metadata;
                Some(match outcome {
                    DemuxOutcome::Frame(frame) => frame,
                    DemuxOutcome::Pending(reason) => {
                        return Ok(pending_after_progress(
                            reason,
                            advanced,
                            packet,
                            self.frame_offset,
                        ));
                    }
                    DemuxOutcome::Eof => {
                        if !needs_eof_drain {
                            return Ok(DecoderChunkOutcome::Eof);
                        }
                        at_eof = true;
                        crate::demuxer::Frame {
                            data: &[],
                            packet_desc: &[],
                            duration: Duration::ZERO,
                            pts: self.spec.duration_for(self.frame_offset)?,
                        }
                    }
                })
            };
            hang_reset!();
            self.origin.observe_packet(frame, at_eof);
            let mut buf = self.output.take().ok_or(DecodeError::InvalidData {
                detail: "decoder output was not prepared",
            })??;
            if let Some(frame) = frame {
                packet.source_bytes = u64::try_from(frame.data.len()).unwrap_or(u64::MAX);
            }
            let result = match frame {
                Some(frame) => self.codec.decode_frame(frame, packet, &mut buf),
                None => self.codec.take_output(&mut buf),
            };
            let decoded = match result {
                Ok(decoded) => decoded,
                Err(error) => {
                    self.output = Some(Ok(buf));
                    return Err(error);
                }
            };
            let mut frames = decoded.frames;
            advanced = true;
            if at_eof && frames == 0 {
                self.output = Some(Ok(buf));
                return Ok(DecoderChunkOutcome::Eof);
            }
            let frame_pts = match frame {
                Some(frame) => frame.pts,
                None => self.codec.decoded_pts().ok_or(DecodeError::InvalidData {
                    detail: "buffered codec output has no presentation timestamp",
                })?,
            };
            let frame_duration = frame.map_or_else(
                || self.codec.spec().duration_for(u64::from(frames)),
                |frame| Ok(frame.duration),
            )?;
            let frame_end = frame_pts.saturating_add(frame_duration);
            let prior_head_strip = self.head_strip.frames();
            let decoded_pts = self.codec.decoded_pts();
            if decoded_pts.is_none() {
                self.head_strip.record(
                    self.spec.frame_at(frame_duration).unwrap_or(u64::MAX),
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
            let mut chunk_pts = self.chunk_pts(frame_pts, frames, decoded_pts, prior_head_strip);
            if self.trim_seek_chunk(&mut buf, &mut frames, &mut chunk_pts, frame_end)? {
                self.output = Some(Ok(buf));
                if zero_frame_budget_reached {
                    return Ok(DecoderChunkOutcome::Advanced);
                }
                continue;
            }
            if frames == 0 {
                self.output = Some(Ok(buf));
                if zero_frame_budget_reached {
                    return Ok(DecoderChunkOutcome::Advanced);
                }
                continue;
            }
            let chunk = self.build_chunk(buf, frames, chunk_pts, decoded.metadata);
            return Ok(DecoderChunkOutcome::Chunk(Box::new(chunk)));
        }
    }

    fn seek_selected(
        &mut self,
        pos: Duration,
        prefix: bool,
        wait: PrepareWait,
    ) -> DecodeResult<DecoderSeekOutcome> {
        if !pos.is_zero() && matches!(self.origin, PcmOriginState::Observing(_)) {
            self.origin = PcmOriginState::Sealed;
        }
        let priming = self.codec.priming(self.demuxer.track_info().codec);
        let outcome = self.demuxer.seek_with_wait(pos, priming, wait)?;
        self.codec.flush()?;
        self.head_strip = HeadStrip::default();
        self.zero_frame_count = 0;
        self.pending_seek_target = Some(if prefix {
            SeekTrim::Prefix(pos)
        } else {
            SeekTrim::Nearest(pos)
        });
        if matches!(self.output, Some(Err(_))) {
            self.output = None;
        }
        Ok(self.apply_seek_outcome(outcome))
    }
}

impl<D, C, S> Decoder for ComposedDecoder<D, C, S>
where
    D: Demuxer + 'static,
    C: FrameCodec,
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn metadata(&self) -> crate::TrackMetadata {
        self.demuxer.metadata()
    }

    fn duration(&self) -> Option<crate::DecoderDuration> {
        match self.demuxer.duration()? {
            crate::DecoderDuration::MediaEnd(end) => {
                let (previous, resolved) = self.edit_projection()?;
                Some(crate::DecoderDuration::MediaEnd(
                    end.checked_add(previous)?.checked_sub(resolved)?,
                ))
            }
            raw @ crate::DecoderDuration::RawLength(_) => Some(raw),
        }
    }

    fn flush_reader_signals(&mut self) {
        if let Some(hooks) = self.hooks.as_mut() {
            hooks.flush();
        }
    }

    fn has_prepared_result(&self) -> bool {
        matches!(
            self.prefill,
            Prefill::Buffered(
                Ok(DecoderChunkOutcome::Chunk(_) | DecoderChunkOutcome::Eof) | Err(_)
            )
        ) || matches!(self.output, Some(Err(_)))
    }

    fn initial_pcm_origin(&self) -> Option<PcmOrigin> {
        match self.origin {
            PcmOriginState::Captured(origin) => Some(origin),
            PcmOriginState::Observing(_) | PcmOriginState::Sealed => None,
        }
    }

    fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        if matches!(self.prefill, Prefill::Seeking(_)) {
            return self.next_chunk_prepared();
        }
        loop {
            self.prepare_next_chunk();
            match self.next_chunk_prepared()? {
                DecoderChunkOutcome::Advanced
                    if self.zero_frame_count < consts::ZERO_FRAME_BUDGET => {}
                DecoderChunkOutcome::Pending(PendingReason::Retry) => {}
                outcome => return Ok(outcome),
            }
        }
    }

    fn next_chunk_prepared(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        if self.past_eof {
            let outcome = DecoderChunkOutcome::Eof;
            self.emit_chunk_signal(&outcome);
            return Ok(outcome);
        }
        if let Prefill::Seeking(reason) = self.prefill {
            let outcome = DecoderChunkOutcome::Pending(reason);
            self.emit_chunk_signal(&outcome);
            return Ok(outcome);
        }
        if matches!(self.prefill, Prefill::Buffered(_)) {
            let Prefill::Buffered(result) = std::mem::replace(&mut self.prefill, Prefill::Complete)
            else {
                unreachable!();
            };
            let outcome = result?;
            if matches!(
                outcome,
                DecoderChunkOutcome::Advanced | DecoderChunkOutcome::Pending(_)
            ) {
                self.prefill = Prefill::Needed;
            }
            self.emit_chunk_signal(&outcome);
            return Ok(outcome);
        }
        let outcome = self.decode_prepared()?;
        if matches!(
            outcome,
            DecoderChunkOutcome::Advanced | DecoderChunkOutcome::Pending(_)
        ) {
            self.prefill = Prefill::Needed;
        }
        self.emit_chunk_signal(&outcome);
        Ok(outcome)
    }

    fn prepare_next_chunk(&mut self) {
        self.prepare_next_chunk_with_wait(PrepareWait::Wait);
    }

    fn prepare_next_chunk_with_wait(&mut self, wait: PrepareWait) {
        if self.past_eof {
            return;
        }
        if self.has_prepared_result() || matches!(self.prefill, Prefill::Seeking(_)) {
            return;
        }
        if matches!(self.prefill, Prefill::Buffered(_)) {
            self.prefill = Prefill::Needed;
        }
        if !self.codec.has_output()
            && let Err(error) = self.demuxer.prepare_frame_with_wait(wait)
        {
            self.output = Some(Err(error));
            return;
        }
        if self.output.is_none() {
            let mut buffer = self.pools.get::<f32>();
            self.output = Some(self.codec.prepare_output(&mut buffer).map(|()| buffer));
        }
        if matches!(self.prefill, Prefill::Needed) {
            self.prefill = Prefill::Buffered(self.decode_prepared());
        }
    }

    fn prepare_seek(&mut self) -> DecodeResult<Option<DecoderSeekOutcome>> {
        self.prepare_seek_with_wait(PrepareWait::Wait)
    }

    fn prepare_seek_with_wait(
        &mut self,
        wait: PrepareWait,
    ) -> DecodeResult<Option<DecoderSeekOutcome>> {
        Ok(self
            .demuxer
            .prepare_seek_with_wait(wait)?
            .map(|outcome| self.apply_seek_outcome(outcome)))
    }

    fn prepared_encoder_delay(&self) -> Option<EncoderDelay> {
        matches!(
            self.prefill,
            Prefill::Buffered(Ok(DecoderChunkOutcome::Chunk(_)))
        )
        .then(|| self.resolved_delay())
        .flatten()
    }

    fn seek(&mut self, pos: Duration) -> DecodeResult<DecoderSeekOutcome> {
        self.seek_selected(pos, false, PrepareWait::Wait)
    }

    fn seek_prefix(&mut self, pos: Duration) -> DecodeResult<DecoderSeekOutcome> {
        self.seek_selected(pos, true, PrepareWait::Wait)
    }

    fn seek_prefix_with_wait(
        &mut self,
        pos: Duration,
        wait: PrepareWait,
    ) -> DecodeResult<DecoderSeekOutcome> {
        self.seek_selected(pos, true, wait)
    }

    fn seek_with_wait(
        &mut self,
        pos: Duration,
        wait: PrepareWait,
    ) -> DecodeResult<DecoderSeekOutcome> {
        self.seek_selected(pos, false, wait)
    }

    fn set_encoder_delay(&mut self, delay: EncoderDelay) -> DecodeResult<()> {
        self.encoder_delay = Some(delay);
        let origin = self.source_media_origin();
        if let Prefill::Buffered(Ok(DecoderChunkOutcome::Chunk(chunk))) = &mut self.prefill {
            chunk.meta.media_origin = origin;
        }
        Ok(())
    }

    fn spec(&self) -> AudioSpec {
        self.spec
    }

    /// The frames between a packet's timestamp and the PCM the decoder has
    /// actually produced for it.
    ///
    /// A codec's PTS bias and observed jumps may explain only part of its
    /// algorithmic strip. The directly observed strip remains authoritative
    /// when output timestamps already account for the removed prefix, including
    /// after a seek. Taking the maximum keeps variant-splice offsets consistent.
    fn timeline_gap_frames(&self) -> u64 {
        let modelled = self
            .codec
            .timestamp_bias_frames()
            .saturating_add(self.timeline_gap_frames);
        self.head_strip.frames().max(modelled)
    }

    fn track_info(&self) -> crate::DecoderTrackInfo {
        let mut info = self.codec.track_info();
        if let Some((edit, media)) = self.resolved_edit() {
            let leading = edit
                .gapless(media, self.spec.sample_rate.get(), None)
                .map_or(0, |gapless| gapless.leading_frames);
            let trailing = if self
                .resolved_delay()
                .is_some_and(|delay| matches!(delay.level, crate::delay::DelayLevel::Declared))
            {
                info.gapless.map_or(0, |gapless| gapless.trailing_frames)
            } else {
                0
            };
            info.gapless = (leading != 0 || trailing != 0)
                .then_some(crate::GaplessInfo::new(leading, trailing));
        }
        info
    }

    fn update_byte_len(&self, len: u64) {
        if let Some(handle) = &self.byte_len_handle {
            handle.store(len, Ordering::Release);
        }
    }

    delegate::delegate! {
        to self {
            #[call(source_media_origin)]
            fn media_origin(&self) -> Option<Duration>;
            #[call(resolved_delay)]
            fn encoder_delay(&self) -> Option<EncoderDelay>;
            #[call(codec_delay_profile)]
            fn delay_profile(&self) -> Option<crate::delay::DelayProfile>;
        }
        to self.demuxer {
            fn input_state(&self) -> InputState;
            fn release_input(&mut self) -> InputState;
        }
    }
}
