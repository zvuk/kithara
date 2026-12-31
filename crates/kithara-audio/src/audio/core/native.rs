use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion, VecKey};
use kithara_decode::{
    Admission, DecoderChunkOutcome as Output, DecoderInput, DecoderSeekOutcome as Seek, ErrorClass,
    GaplessMode::MediaOnly, TypedStream,
};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::{Chunk, Sample, SampleRepr};
use kithara_stream::{PendingReason, PlayheadState, PlayheadWrite, ReaderControl};

use crate::{
    Audio, AudioReadError, AudioSource, DecodeError, Fetch, SeekOutcome, SourceDiscontinuity,
    TrackFailureKind, TrackStep, WaitingReason, map_decode_error_kind, pipeline::gapless,
};

struct Native<T: SampleRepr, S>
where
    Sample<T>: Send,
{
    playhead: Arc<dyn PlayheadWrite>,
    pending: Option<Duration>,
    control: ReaderControl,
    stream: TypedStream<T, S>,
}

impl<T: SampleRepr> Audio<(), Chunk<T>>
where
    Sample<T>: Send,
    Chunk<T>: Send,
{
    /// Open a file-like input at its native rate. The lane owns variant selection.
    /// Resumable inputs must notify the supplied control when bytes become available.
    /// # Errors
    /// Returns an input, codec or precision failure.
    pub fn open<S, I, F>(
        input: F,
        pools: PoolRegion<S>,
        admission: Admission,
        abr: Option<kithara_abr::AbrHandle>,
        cancel: &CancelToken,
    ) -> Result<Self, AudioReadError>
    where
        S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
        I: DecoderInput + 'static,
        F: FnOnce(ReaderControl) -> I,
    {
        let child = cancel.child();
        let control = ReaderControl::new(Some(child.clone()));
        let input = input(control.clone());
        let stream = TypedStream::<T, S>::open(input, pools, admission, None, 0, control.clone())?;
        let (spec, format) = (stream.spec(), stream.format());
        let playhead: Arc<dyn PlayheadWrite> = Arc::new(PlayheadState::new());
        let source = Native::new(stream, playhead.clone(), control);
        let mut audio = Self::with_cancel(source, spec, playhead, abr, child);
        audio.native = Some((admission, format));
        Ok(audio)
    }

    /// Replace the encoded input under the original admission policy.
    /// The new input must use its own supplied control for readiness notifications.
    /// # Errors
    /// An incompatible variant ends delivery before any new PCM can advance the cursor.
    pub fn replace<S, I, F>(
        &mut self,
        input: F,
        pools: PoolRegion<S>,
        index: usize,
        target: Duration,
    ) -> Result<SeekOutcome, AudioReadError>
    where
        S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
        I: DecoderInput + 'static,
        F: FnOnce(ReaderControl) -> I,
    {
        self.discard_stale();
        if let Some(failure) = self.failure {
            return Err(AudioReadError::Stream {
                what: "switch variant",
                source: crate::FailureSource::ProducerAfterSeek { failure },
            });
        }
        let Some((admission, _)) = self.native else {
            return Err(DecodeError::InvalidData {
                detail: "no active typed decoder",
            }
            .into());
        };
        let revision = self.source.discontinuity().map_or(0, |d| d.revision());
        let control = ReaderControl::new(Some(self.cancel.clone()));
        let input = input(control.clone());
        self.current_chunk = None;
        self.cursor.clear();
        let stream = TypedStream::<T, S>::open(
            input,
            pools,
            admission,
            Some(index),
            revision,
            control.clone(),
        )
        .inspect_err(|error| {
            let failure = if matches!(error.classify(), ErrorClass::Interrupted)
                || self.cancel.is_cancelled()
            {
                TrackFailureKind::SourceCancelled
            } else {
                TrackFailureKind::Decode {
                    kind: map_decode_error_kind(error),
                }
            };
            self.failure = Some(failure);
            self.release_seek_lock();
        })?;
        self.native = Some((admission, stream.format()));
        self.cursor.set_spec(stream.spec());
        self.source = Box::new(Native::new(stream, self.playhead.clone(), control));
        self.seek_controlled(target, false)
    }
}

impl<T: SampleRepr, S> Native<T, S>
where
    Sample<T>: Send,
    S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>>,
{
    fn new(
        stream: TypedStream<T, S>,
        playhead: Arc<dyn PlayheadWrite>,
        control: ReaderControl,
    ) -> Self {
        let source = Self {
            playhead,
            pending: None,
            control,
            stream,
        };
        source.publish_duration();
        source
    }

    fn publish_duration(&self) {
        let stream = &self.stream;
        let origin = gapless::visible_origin(stream.raw_origin(), stream.profile(), MediaOnly);
        self.playhead.set_duration(gapless::visible_duration(
            stream.duration(),
            stream.profile(),
            MediaOnly,
            origin,
            stream.media_origin(),
        ));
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
        Some(SourceDiscontinuity::new(
            self.stream.revision(),
            self.stream.spec(),
        ))
    }

    fn media_end(&self) -> Option<Duration> {
        gapless::media_end(
            self.stream.duration(),
            self.stream.profile(),
            MediaOnly,
            self.playhead.duration(),
            self.visible_origin(),
            self.media_origin(),
            None,
        )
    }

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let end = self
            .visible_origin()
            .and_then(|v| v.checked_add(self.playhead.duration()?));
        self.pending = None;
        Ok(match self.stream.seek(target, end) {
            Err(DecodeError::Interrupted) | Ok(Seek::Pending(PendingReason::SessionRetired)) => {
                return Err(AudioReadError::Stream {
                    what: "seek decoded source",
                    source: crate::FailureSource::ProducerAfterSeek {
                        failure: TrackFailureKind::SourceCancelled,
                    },
                });
            }
            Err(error) => return Err(error.into()),
            Ok(Seek::Pending(reason)) => {
                self.pending = Some(target);
                SeekOutcome::Pending { target, reason }
            }
            Ok(Seek::Landed { landed_at, .. }) => {
                self.playhead.set_position(landed_at);
                SeekOutcome::Landed { target, landed_at }
            }
            Ok(Seek::PastEof { duration }) => {
                self.playhead.set_position(duration);
                SeekOutcome::PastEof { target, duration }
            }
        })
    }

    fn set_host_sample_rate(&mut self, _: NonZeroU32) {}

    fn step_track(&mut self) -> TrackStep<Self::Chunk> {
        if let Some(target) = self.pending {
            match self.seek(target) {
                Ok(SeekOutcome::Pending { .. }) => {
                    return TrackStep::Blocked(WaitingReason::OperationPending);
                }
                Err(error) => return TrackStep::Failed(TrackFailureKind::from(&error)),
                Ok(_) => {}
            }
        }
        self.stream.prepare();
        self.publish_duration();
        match self
            .stream
            .next_chunk(self.visible_origin(), self.media_end())
        {
            Ok(Output::Chunk(chunk)) => TrackStep::Produced(Fetch::data(*chunk)),
            Ok(Output::Pending(_)) => TrackStep::Blocked(WaitingReason::Waiting),
            Ok(Output::Advanced) => TrackStep::StateChanged,
            Ok(Output::Eof) => TrackStep::Eof,
            Err(DecodeError::Interrupted) => TrackStep::Failed(TrackFailureKind::SourceCancelled),
            Err(error) => TrackStep::Failed(TrackFailureKind::Decode {
                kind: map_decode_error_kind(&error),
            }),
        }
    }

    fn visible_origin(&self) -> Option<Duration> {
        gapless::visible_origin(self.stream.raw_origin(), self.stream.profile(), MediaOnly)
    }

    delegate::delegate! {
        to self.control {
            #[call(cancel)]
            fn cancel_source(&mut self);
            fn is_cancelled(&self) -> bool;
        }
        to self.stream {
            #[expr(Some($.sample_rate))]
            #[call(spec)]
            fn host_sample_rate(&self) -> Option<NonZeroU32>;
            fn media_origin(&self) -> Option<Duration>;
        }
    }
}
