use std::{num::NonZeroUsize, ops::ControlFlow};

use kithara_audio_cache::PacketTimeline;
use kithara_decode::DecodeError;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, SourceSpan};
use kithara_test_utils::kithara;

use super::{
    super::{
        ReadChunk, chunk_position,
        cursor::{ReadBuffer, source_spans_coalesce},
    },
    Audio,
};
use crate::{
    AudioEvent, AudioReadError, ChunkOutcome, FailureSource, Fetch, PendingReason, ReadOutcome,
    SeekLifecycleStage, SegmentLocation, SourceEnd, SourceRead, TrackFailureKind, TrackStep,
    map_decode_error_kind,
};

impl AudioEvent {
    pub(crate) fn seek_committed(position: Duration, packet: Option<&AudioChunkInfo>) -> [Self; 2] {
        let location = packet.map_or_else(SegmentLocation::default, |meta| {
            SegmentLocation::new(meta.variant_index, meta.segment_index, None, None)
        });
        [
            Self::SeekLifecycle {
                location,
                stage: SeekLifecycleStage::OutputCommitted,
            },
            Self::SeekComplete { position },
        ]
    }
}

impl<S, C: ReadChunk> Audio<S, C> {
    pub(super) fn admit(&mut self, step: TrackStep<C>) -> TrackStep<C> {
        self.discard_stale();
        if let TrackStep::Produced(Fetch::Data { data, source_end }) = step {
            let stale = self
                .failure
                .map_or_else(|| C::stale(data.info(), self.source.as_ref()), Err)
                .and_then(|stale| {
                    if !stale {
                        data.interleaved()
                            .map_err(|error| TrackFailureKind::Decode {
                                kind: map_decode_error_kind(&error),
                            })?;
                    }
                    Ok(stale)
                });
            if matches!(stale, Ok(false)) {
                return TrackStep::Produced(Fetch::Data { data, source_end });
            }
            self.source.retire_chunk(data);
            return stale.map_or_else(TrackStep::Failed, |_| TrackStep::StateChanged);
        }
        self.failure.map_or(step, TrackStep::Failed)
    }

    pub(super) fn commit_read(&mut self, meta: AudioChunkInfo) {
        self.release_seek_lock();
        if std::mem::take(&mut self.seek_pending) {
            for event in AudioEvent::seek_committed(meta.timestamp, Some(&meta)) {
                self.emit.enqueue(event);
            }
        }
    }

    pub(super) fn discard_stale(&mut self) {
        if self.is_cancelled() && self.failure.is_none() {
            self.source.cancel_source();
            self.failure = Some(TrackFailureKind::SourceCancelled);
        } else if self.failure.is_none() {
            let Some(chunk) = &self.current_chunk else {
                return;
            };
            match C::stale(chunk.info(), self.source.as_ref()) {
                Ok(false) => return,
                Ok(true) => {}
                Err(failure) => self.failure = Some(failure),
            }
        }
        if self.failure.is_some() {
            self.release_seek_lock();
        }
        if let Some(chunk) = self.current_chunk.take() {
            self.source.retire_chunk(chunk);
        }
        self.cursor.clear();
    }

    fn emit_progress(&mut self, position_ms: u64) {
        self.last_progress_emit = Some(position_ms);
        let total_ms = self
            .duration()
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        let decoded_ms =
            u64::try_from(self.playhead.decoded_frontier().as_millis()).unwrap_or(u64::MAX);
        self.emit.enqueue(AudioEvent::PlaybackProgress {
            position_ms,
            total_ms,
            buffered_ms: Some(total_ms.map_or(decoded_ms, |total| decoded_ms.min(total))),
        });
    }

    fn position_ms(&self) -> u64 {
        u64::try_from(self.position().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn publish_final_progress(&mut self) {
        let position_ms = self.position_ms();
        if self.last_progress_emit != Some(position_ms) {
            self.emit_progress(position_ms);
        }
    }

    pub(super) fn publish_progress(&mut self) {
        let position_ms = self.position_ms();
        if self.last_progress_emit.is_some_and(|last| {
            position_ms.abs_diff(last) < crate::consts::PROGRESS_EMIT_MIN_DELTA_MS
        }) {
            return;
        }
        self.emit_progress(position_ms);
    }
}

impl<S, C: ReadChunk> Audio<S, C> {
    /// Pull a chunk on the owning thread.
    ///
    /// # Errors
    /// Returns a source or decoder failure.
    pub fn next_chunk(&mut self) -> Result<ChunkOutcome<C>, AudioReadError> {
        self.discard_stale();
        let chunk = if let Some(chunk) = self.current_chunk.take() {
            chunk.remaining(self.cursor.consumed_frames())?
        } else {
            None
        };
        let outcome = match chunk {
            Some(chunk) => ChunkOutcome::Chunk(Box::new(chunk)),
            None => self.pull_chunk()?,
        };
        if let ChunkOutcome::Chunk(chunk) = &outcome {
            self.cursor.begin_chunk(chunk.as_ref());
            let meta = chunk.info();
            self.playhead.advance(&chunk_position(&meta));
            self.source
                .commit_source_end(source_end(&meta, u64::from(meta.frames))?, meta);
            if meta.frames > 0 {
                self.commit_read(meta);
            }
            self.publish_progress();
            self.emit.flush();
        }
        Ok(outcome)
    }

    /// Prepare one initial chunk without moving work to another thread.
    ///
    /// # Errors
    /// Returns a source or decoder failure.
    pub fn preload(&mut self) -> Result<(), AudioReadError> {
        self.discard_stale();
        self.preloaded = true;
        if self.current_chunk.is_none()
            && let ChunkOutcome::Chunk(chunk) = self.pull_chunk()?
        {
            self.cursor.begin_chunk(chunk.as_ref());
            self.current_chunk = Some(*chunk);
        }
        Ok(())
    }

    fn pull_chunk(&mut self) -> Result<ChunkOutcome<C>, AudioReadError> {
        if let Some(failure) = self.failure {
            return Err(AudioReadError::Stream {
                what: "read decoded source",
                source: FailureSource::Producer { failure },
            });
        }
        let _ = self.source.prepare_deferred();
        let step = self.source.step_track();
        self.source.finish_deferred();
        match self.admit(step) {
            TrackStep::Produced(Fetch::Data { data, .. }) => {
                Ok(ChunkOutcome::Chunk(Box::new(data)))
            }
            TrackStep::Produced(Fetch::NaturalEof) | TrackStep::Eof => {
                self.seek_pending = false;
                self.release_seek_lock();
                self.publish_final_progress();
                self.emit.flush();
                Ok(ChunkOutcome::Eof {
                    position: self.position(),
                })
            }
            TrackStep::Produced(Fetch::Failure { failure }) | TrackStep::Failed(failure) => {
                self.failure = Some(failure);
                self.release_seek_lock();
                Err(AudioReadError::Stream {
                    what: "read decoded source",
                    source: FailureSource::Producer { failure },
                })
            }
            TrackStep::Blocked(_) | TrackStep::StateChanged => Ok(ChunkOutcome::Pending {
                reason: PendingReason::StreamBackpressure,
                position: self.position(),
            }),
        }
    }
}

impl<S, C: ReadChunk> Audio<S, C> {
    fn ensure_read_chunk(&mut self) -> Result<ControlFlow<ChunkOutcome<C>>, AudioReadError> {
        self.discard_stale();
        if self.current_chunk.is_some() {
            return Ok(ControlFlow::Continue(()));
        }
        match self.pull_chunk()? {
            ChunkOutcome::Chunk(chunk) => {
                self.cursor.clear();
                self.current_chunk = Some(*chunk);
                Ok(ControlFlow::Continue(()))
            }
            outcome => Ok(ControlFlow::Break(outcome)),
        }
    }

    fn finish_read(
        &mut self,
        written: usize,
        source_span: Option<SourceSpan>,
        eof: bool,
    ) -> ReadOutcome {
        if let Some(count) = NonZeroUsize::new(written) {
            self.release_seek_lock();
            self.publish_progress();
            self.emit.flush();
            return ReadOutcome::Frames {
                count,
                source_span,
                position: self.position(),
            };
        }
        if eof {
            ReadOutcome::Eof {
                position: self.position(),
            }
        } else {
            ReadOutcome::Pending {
                reason: PendingReason::StreamBackpressure,
                position: self.position(),
            }
        }
    }

    /// Copy interleaved samples from the open source.
    ///
    /// # Errors
    /// Returns invalid buffer geometry or a source failure.
    pub fn read(&mut self, output: &mut [C::Element]) -> Result<ReadOutcome, AudioReadError> {
        self.read_into(ReadBuffer::Interleaved(output), false)
            .map(|(read, _)| read)
    }

    #[kithara::hang_watchdog]
    pub(super) fn read_into(
        &mut self,
        mut output: ReadBuffer<'_, '_, C::Element>,
        preserve_timeline: bool,
    ) -> Result<SourceRead, AudioReadError> {
        let capacity = output.capacity()?;
        let mut written = 0usize;
        let mut source_span: Option<SourceSpan> = None;
        let mut source_meta: Option<AudioChunkInfo> = None;
        let mut packet = None;
        let mut output_frames = 0u64;
        let mut eof = false;
        while written < capacity {
            hang_tick!();
            match self.ensure_read_chunk() {
                Err(_) if written > 0 => break,
                Err(error) => return Err(error),
                Ok(ControlFlow::Break(outcome)) => {
                    eof = matches!(outcome, ChunkOutcome::Eof { .. });
                    break;
                }
                Ok(ControlFlow::Continue(())) => {}
            }
            let Some(chunk) = self.current_chunk.as_mut() else {
                break;
            };
            let span = Some(chunk.geometry()?);
            let meta = chunk.info();
            if written > 0
                && !read_geometry_coalesces(
                    preserve_timeline,
                    source_meta,
                    &meta,
                    (source_span, output_frames),
                    span,
                )
            {
                break;
            }
            self.cursor.set_spec(meta.spec);
            let consumed = self.cursor.consumed_frames();
            let copied =
                self.cursor
                    .copy_into(chunk, span, &mut output, written, self.playhead.as_ref())?;
            self.source
                .commit_source_end(source_end(&meta, self.cursor.consumed_frames())?, meta);
            written += copied.count;
            if copied.count > 0 {
                if preserve_timeline {
                    packet.get_or_insert((meta, consumed));
                }
                source_meta = Some(meta);
                self.commit_read(meta);
                hang_reset!();
            }
            output_frames = output_frames.saturating_add(copied.output_frames);
            source_span = join_read_spans(source_span, copied.source_span);
            if copied.finished {
                self.current_chunk = None;
            } else if copied.count == 0 {
                break;
            }
        }
        Ok((self.finish_read(written, source_span, eof), packet))
    }

    /// Copy samples into equal-length channel planes.
    ///
    /// # Errors
    /// Returns invalid plane geometry or a source failure.
    pub fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [C::Element]],
    ) -> Result<ReadOutcome, AudioReadError> {
        self.read_into(ReadBuffer::Planar(output), false)
            .map(|(read, _)| read)
    }
}

fn read_geometry_coalesces(
    preserve_timeline: bool,
    previous_meta: Option<AudioChunkInfo>,
    current_meta: &AudioChunkInfo,
    (previous_span, output_frames): (Option<SourceSpan>, u64),
    current_span: Option<SourceSpan>,
) -> bool {
    let changed = previous_meta.is_some_and(|previous| {
        previous.spec != current_meta.spec
            || previous.source_revision != current_meta.source_revision
            || previous.variant_index != current_meta.variant_index
            || previous.visible_origin != current_meta.visible_origin
            || previous.media_origin != current_meta.media_origin
            || (preserve_timeline
                && !PacketTimeline::is_continuation(
                    &previous,
                    u64::from(previous.frames),
                    current_meta,
                ))
    });
    !changed
        && source_spans_coalesce(
            previous_span,
            output_frames,
            current_span,
            u64::from(current_meta.frames),
        )
}

fn join_read_spans(previous: Option<SourceSpan>, next: Option<SourceSpan>) -> Option<SourceSpan> {
    match (previous, next) {
        (Some(previous), Some(next)) => previous.followed_by(next),
        (None, span) => span,
        _ => None,
    }
}

pub(super) fn source_end(meta: &AudioChunkInfo, consumed: u64) -> Result<SourceEnd, DecodeError> {
    if let Some(span) = meta.source_span {
        let span = span
            .for_output_range(0..consumed)
            .ok_or(DecodeError::InvalidData {
                detail: "rendered source mapping does not cover PCM",
            })?;
        return Ok(SourceEnd::new(span.end(), span.sample_rate())
            .with_mapping_revision(span.mapping_revision()));
    }
    Ok(SourceEnd::new(
        meta.frame_offset.saturating_add(consumed),
        meta.spec.sample_rate,
    )
    .with_mapping_revision(meta.mapping_revision))
}
