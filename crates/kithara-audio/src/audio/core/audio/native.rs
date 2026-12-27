use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion, VecKey};
use kithara_decode::{
    Admission, DecoderChunkOutcome, DecoderInput, DecoderSeekOutcome, TypedStream,
};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::{Chunk, Sample, SampleRepr};
use kithara_stream::{PlayheadState, PlayheadWrite, ReaderControl};

use crate::{
    Audio, AudioReadError, AudioSource, DecodeError, Fetch, SeekOutcome, SourceDiscontinuity,
    TrackFailureKind, TrackStep, WaitingReason, map_decode_error_kind,
};

struct Native<T: SampleRepr, S>
where
    Sample<T>: Send,
{
    stream: TypedStream<T, S>,
    playhead: Arc<dyn PlayheadWrite>,
    pending: Option<Duration>,
}

impl<T: SampleRepr> Audio<(), Chunk<T>>
where
    Sample<T>: Send,
    Chunk<T>: Send,
{
    /// Open a file-like input at its native rate. The lane owns variant selection.
    /// # Errors
    /// Returns an input, codec or precision failure.
    pub fn open_typed<S>(
        input: impl DecoderInput + 'static,
        pools: PoolRegion<S>,
        admission: Admission,
        abr: Option<kithara_abr::AbrHandle>,
        cancel: CancelToken,
    ) -> Result<Self, AudioReadError>
    where
        S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
    {
        let control = ReaderControl::new(Some(cancel.clone()));
        let stream = TypedStream::<T, S>::open(input, pools, admission, None, 0, control)?;
        let spec = stream.spec();
        let format = stream.format();
        let playhead: Arc<dyn PlayheadWrite> = Arc::new(PlayheadState::new());
        let source = Native {
            stream,
            playhead: playhead.clone(),
            pending: None,
        };
        let mut audio = Self::from_source(source, spec, playhead, abr, cancel);
        audio.native = Some((admission, format));
        Ok(audio)
    }

    /// Replace the encoded input at a variant boundary. Keep the original admission policy.
    /// # Errors
    /// An incompatible variant ends delivery before any new PCM can advance the cursor.
    pub fn switch_variant<S>(
        &mut self,
        input: impl DecoderInput + 'static,
        pools: PoolRegion<S>,
        index: usize,
        target: Duration,
    ) -> Result<SeekOutcome, AudioReadError>
    where
        S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
    {
        let Some((admission, _)) = self.native.filter(|_| self.failure.is_none()) else {
            return Err(DecodeError::InvalidData { detail: "no active typed decoder" }.into());
        };
        let revision = self.source.discontinuity().map_or(0, |d| d.revision());
        let control = ReaderControl::new(Some(self.cancel.clone()));
        self.current_chunk = None;
        self.cursor.clear();
        let stream = TypedStream::<T, S>::open(input, pools, admission, Some(index), revision, control)
            .inspect_err(|error| {
                self.failure = Some(TrackFailureKind::Decode { kind: map_decode_error_kind(error) });
                self.release_seek_lock();
            })?;
        self.native = Some((admission, stream.format()));
        self.source = Box::new(Native {
            stream,
            playhead: self.playhead.clone(),
            pending: None,
        });
        self.seek_controlled(target, false)
    }
}

impl<T: SampleRepr, S> Native<T, S>
where
    Sample<T>: Send,
{
    fn settle(&mut self, target: Duration, outcome: DecoderSeekOutcome) -> SeekOutcome {
        self.pending = None;
        match outcome {
            DecoderSeekOutcome::Pending(reason) => {
                self.pending = Some(target);
                SeekOutcome::Pending { target, reason }
            }
            DecoderSeekOutcome::Landed { landed_at, .. } => {
                self.playhead.set_position(landed_at);
                SeekOutcome::Landed { target, landed_at }
            }
            DecoderSeekOutcome::PastEof { duration } => {
                self.playhead.set_position(duration);
                SeekOutcome::PastEof { target, duration }
            }
        }
    }
}

impl<T: SampleRepr, S> AudioSource for Native<T, S>
where
    Sample<T>: Send,
    Chunk<T>: Send,
    S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
{
    type Chunk = Chunk<T>;

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        Some(SourceDiscontinuity::new(self.stream.revision(), self.stream.spec()))
    }

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        Some(self.stream.spec().sample_rate)
    }

    fn set_host_sample_rate(&mut self, _: NonZeroU32) {}

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let outcome = self.stream.seek(target)?;
        Ok(self.settle(target, outcome))
    }

    fn step_track(&mut self) -> TrackStep<Self::Chunk> {
        let failed = |error| TrackStep::Failed(TrackFailureKind::Decode {
            kind: map_decode_error_kind(&error),
        });
        if let Some(target) = self.pending {
            match self.stream.prepare_seek() {
                Ok(Some(outcome)) => {
                    self.settle(target, outcome);
                }
                Ok(None) => return TrackStep::Blocked(WaitingReason::OperationPending),
                Err(error) => return failed(error),
            }
        }
        match self.stream.next_chunk() {
            Ok(DecoderChunkOutcome::Chunk(chunk)) => TrackStep::Produced(Fetch::data(*chunk)),
            Ok(DecoderChunkOutcome::Pending(_)) => TrackStep::Blocked(WaitingReason::Waiting),
            Ok(DecoderChunkOutcome::Advanced) => TrackStep::StateChanged,
            Ok(DecoderChunkOutcome::Eof) => TrackStep::Eof,
            Err(error) => failed(error),
        }
    }
}
