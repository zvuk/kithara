use std::{num::NonZeroU32, sync::atomic::Ordering};

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
use kithara_stream::{AudioCodec, PendingReason};

use super::{
    ComposedDecoder, DecoderRuntime, HeadStrip, PcmOriginState, Prefill, state::PacketBuffer,
};
use crate::{
    DecoderDuration, DecoderTrackInfo, GaplessInfo, InputState, PcmOrigin, PrepareWait,
    codec::FrameCodec,
    consts,
    delay::{DelayLevel, DelayProfile, EncoderDelay},
    demuxer::Demuxer,
    error::DecodeResult,
    traits::{Decoder, DecoderChunkOutcome, DecoderSeekOutcome},
};

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    pub(crate) fn new(demuxer: D, codec: C, runtime: DecoderRuntime<S>) -> Self {
        let spec = codec.spec();
        Self {
            demuxer,
            codec,
            spec,
            source_revision: 0,
            variant_index: None,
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

    fn emit_chunk_signal(&mut self, outcome: &DecoderChunkOutcome<B::Chunk>) {
        let Some(signal) = outcome.reader_signal() else {
            return;
        };
        if let Some(hooks) = self.hooks.as_mut() {
            hooks.on_chunk(signal);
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

    fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome<B::Chunk>> {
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

    pub(super) fn next_chunk_prepared(&mut self) -> DecodeResult<DecoderChunkOutcome<B::Chunk>> {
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

    pub(super) fn prepare_next_chunk_with_wait(&mut self, wait: PrepareWait) {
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
            let mut buffer = self.pools.get::<B::Key>();
            self.output = Some(self.codec.prepare_output(&mut buffer).map(|()| buffer));
        }
        if matches!(self.prefill, Prefill::Needed) {
            self.prefill = Prefill::Buffered(self.decode_prepared());
        }
    }
}

impl<D, C, S> Decoder for ComposedDecoder<D, C, S>
where
    D: Demuxer + 'static,
    C: FrameCodec,
    S: HasPool<f32> + Send + Sync + 'static,
{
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

    /// The frames between a packet's timestamp and the PCM the decoder
    /// produced for it.
    ///
    /// A codec's PTS bias and observed jumps can explain only part of its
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

    fn track_info(&self) -> DecoderTrackInfo {
        let mut info = self.codec.track_info();
        if let Some((edit, media)) = self.resolved_edit() {
            let leading = edit
                .gapless(media, self.spec.sample_rate.get(), None)
                .map_or(0, |gapless| gapless.leading_frames);
            let trailing = if self
                .resolved_delay()
                .is_some_and(|delay| matches!(delay.level, DelayLevel::Declared))
            {
                info.gapless.map_or(0, |gapless| gapless.trailing_frames)
            } else {
                0
            };
            info.gapless =
                (leading != 0 || trailing != 0).then_some(GaplessInfo::new(leading, trailing));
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
            fn duration(&self) -> Option<DecoderDuration>;
            fn flush_reader_signals(&mut self);
            fn has_prepared_result(&self) -> bool;
            fn initial_pcm_origin(&self) -> Option<PcmOrigin>;
            fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome>;
            fn next_chunk_prepared(&mut self) -> DecodeResult<DecoderChunkOutcome>;
            fn prepare_next_chunk(&mut self);
            fn prepare_next_chunk_with_wait(&mut self, wait: PrepareWait);
            fn prepare_seek(&mut self) -> DecodeResult<Option<DecoderSeekOutcome>>;
            fn prepare_seek_with_wait(
                &mut self,
                wait: PrepareWait,
            ) -> DecodeResult<Option<DecoderSeekOutcome>>;
            #[expr(Some($))]
            #[call(codec_kind)]
            fn codec(&self) -> Option<AudioCodec>;
            #[call(source_media_origin)]
            fn media_origin(&self) -> Option<Duration>;
            #[call(resolved_delay)]
            fn encoder_delay(&self) -> Option<EncoderDelay>;
            #[call(codec_delay_profile)]
            fn delay_profile(&self) -> Option<DelayProfile>;
            #[call(codec_sample_rate)]
            fn native_sample_rate(&self) -> NonZeroU32;
        }
        to self.demuxer {
            fn metadata(&self) -> crate::TrackMetadata;
            fn input_state(&self) -> InputState;
            fn release_input(&mut self) -> InputState;
        }
    }
}
