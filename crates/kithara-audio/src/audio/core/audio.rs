use std::{marker::PhantomData, num::NonZeroU32};

use kithara_decode::TrackMetadata;
use kithara_events::{DeferredBus, EventBus};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::{AudioChunk, AudioSpec};
use kithara_stream::{Activity, ActivityWriter, PlayheadRead, PlayheadWrite};

use super::{
    super::{ReadChunk, cursor::ChunkCursor},
    context::AudioContext,
};
use crate::{AudioReadError, AudioSource, FailureSource, SeekOutcome, TrackFailureKind};

/// Open decoded source owned and driven by one lane thread.
pub struct Audio<S, C: ReadChunk = AudioChunk> {
    pub(super) source: Box<dyn AudioSource<Chunk = C>>,
    pub(super) playhead: Arc<dyn PlayheadWrite>,
    pub(super) emit: Arc<DeferredBus<crate::AudioLaneEvent>>,
    pub(super) seek_pending: bool,
    pub(super) last_progress_emit: Option<u64>,
    metadata: TrackMetadata,
    abr: Option<kithara_abr::AbrHandle>,
    seek_lock: Option<kithara_abr::AbrHandle>,
    activity: Activity,
    activity_writer: Option<ActivityWriter>,
    pub(super) cancel: CancelToken,
    pub(super) cursor: ChunkCursor,
    pub(super) decoded_source: Option<(u64, Option<usize>)>,
    pub(super) current_chunk: Option<C>,
    pub(super) preloaded: bool,
    pub(super) failure: Option<TrackFailureKind>,
    #[cfg(feature = "symphonia")]
    pub(super) native: Option<(kithara_decode::Admission, kithara_decode::PcmFormat)>,
    marker: PhantomData<fn() -> S>,
}

impl<C: ReadChunk> Audio<(), C> {
    pub(super) fn with_cancel<A: AudioSource<Chunk = C>>(
        source: A,
        spec: AudioSpec,
        playhead: Arc<dyn PlayheadWrite>,
        abr: Option<kithara_abr::AbrHandle>,
        cancel: CancelToken,
    ) -> Self {
        let activity = ActivityWriter::new();
        let context = AudioContext {
            playhead,
            emit: Arc::new(DeferredBus::new(
                EventBus::default(),
                crate::consts::AUDIO_EVENT_CAPACITY,
            )),
            metadata: TrackMetadata::default(),
            abr,
            activity: activity.reader(),
            activity_writer: Some(activity),
            cancel,
        };
        Self::new(Box::new(source), context, spec)
    }

    /// Bind one prepared PCM source and its playhead to the reader.
    /// The source must update this playhead at seek settlement.
    /// Typed sources must report the current revision and format through `discontinuity`.
    #[must_use]
    pub fn with_source<A: AudioSource<Chunk = C>>(
        source: A,
        spec: AudioSpec,
        playhead: Arc<dyn PlayheadWrite>,
        abr: Option<kithara_abr::AbrHandle>,
        cancel: &CancelToken,
    ) -> Self {
        Self::with_cancel(source, spec, playhead, abr, cancel.child())
    }
}

impl<S, C: ReadChunk> Audio<S, C> {
    pub(in crate::audio) fn new(
        source: Box<dyn AudioSource<Chunk = C>>,
        context: AudioContext,
        spec: AudioSpec,
    ) -> Self {
        Self {
            source,
            playhead: context.playhead,
            emit: context.emit,
            seek_pending: false,
            last_progress_emit: None,
            metadata: context.metadata,
            abr: context.abr,
            seek_lock: None,
            activity: context.activity,
            activity_writer: context.activity_writer,
            cancel: context.cancel,
            cursor: ChunkCursor::new(spec),
            decoded_source: None,
            current_chunk: None,
            preloaded: false,
            failure: None,
            #[cfg(feature = "symphonia")]
            native: None,
            marker: PhantomData,
        }
    }

    #[must_use]
    pub fn abr_handle(&self) -> Option<kithara_abr::AbrHandle> {
        self.abr.clone()
    }

    #[must_use]
    pub fn activity(&self) -> Activity {
        self.activity.clone()
    }

    #[must_use]
    pub fn current_variant(&self) -> Option<kithara_abr::VariantInfo> {
        self.abr.as_ref()?.current_variant()
    }

    #[must_use]
    pub const fn is_preloaded(&self) -> bool {
        self.preloaded
    }

    #[must_use]
    pub const fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }

    #[must_use]
    pub fn spec(&self) -> AudioSpec {
        self.cursor.spec()
    }

    /// Transfer the sole loader-priority writer to the owning lane.
    pub fn take_activity_writer(&mut self) -> Option<ActivityWriter> {
        self.activity_writer.take()
    }

    delegate::delegate! {
        to self.source {
            /// Raw decoded-source coordinate of content zero: track-media zero past the codec's leading frames, so every variant of one stream shares it.
            #[must_use]
            pub fn media_origin(&self) -> Option<Duration>;
            /// Logical media endpoint owned by the current source generation.
            #[must_use]
            pub fn media_end(&self) -> Option<Duration>;
            /// Original raw coordinate of the first visible PCM frame.
            #[must_use]
            pub fn visible_origin(&self) -> Option<Duration>;
        }
        to self.playhead {
            #[must_use]
            pub fn position(&self) -> Duration;
            #[must_use]
            pub fn duration(&self) -> Option<Duration>;
            #[must_use]
            #[call(clone)]
            pub fn playhead_read(&self) -> Arc<dyn PlayheadRead>;
        }
    }
}

impl<S, C: ReadChunk> Audio<S, C> {
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled() || self.source.is_cancelled()
    }

    #[cfg(feature = "symphonia")]
    const fn is_native(audio: &Self) -> bool {
        audio.native.is_some()
    }

    #[cfg(not(feature = "symphonia"))]
    const fn is_native(_: &Self) -> bool {
        false
    }

    pub(super) fn release_seek_lock(&mut self) {
        if let Some(abr) = self.seek_lock.take() {
            abr.unlock();
        }
    }

    /// Seek inside the open source, discarding locally buffered PCM.
    /// Pending input is continued by deferred preparation on the owning lane.
    ///
    /// # Errors
    /// Returns a source or decoder failure without rebuilding for a seek failure.
    pub fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        if Self::is_native(self) {
            return self.seek_controlled(position, false);
        }
        self.seek_selected(position, false)
    }

    pub(super) fn seek_controlled(
        &mut self,
        position: Duration,
        for_render: bool,
    ) -> Result<SeekOutcome, AudioReadError> {
        if self.seek_lock.is_none()
            && let Some(abr) = &self.abr
        {
            abr.lock();
            self.seek_lock = Some(abr.clone());
        }
        let result = self.seek_selected(position, for_render);
        self.seek_pending = matches!(
            result,
            Ok(SeekOutcome::Landed { .. } | SeekOutcome::Pending { .. })
        );
        if !self.seek_pending {
            self.release_seek_lock();
        }
        result
    }

    fn seek_selected(
        &mut self,
        position: Duration,
        for_render: bool,
    ) -> Result<SeekOutcome, AudioReadError> {
        self.seek_pending = false;
        self.last_progress_emit = None;
        self.discard_stale();
        if let Some(failure) = self.failure {
            return Err(AudioReadError::Stream {
                what: "seek decoded source",
                source: FailureSource::ProducerAfterSeek { failure },
            });
        }
        self.current_chunk = None;
        self.cursor.clear();
        let result = if for_render {
            self.source.seek_for_render(position)
        } else {
            self.source.seek(position)
        };
        if let Err(error) = &result {
            self.failure = Some(TrackFailureKind::from(error));
        }
        if !matches!(result, Ok(SeekOutcome::Pending { .. }))
            && let Some(spec) = self.source.prepare_deferred()
        {
            self.cursor.set_spec(spec);
        }
        self.source.finish_deferred();
        result
    }

    /// Rebuild the decoder at a host-rate change on the owning thread.
    /// A rebuild error becomes the source's terminal read failure.
    pub fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        if Self::is_native(self) {
            return;
        }
        if self.source.host_sample_rate() == Some(rate) {
            return;
        }
        self.current_chunk = None;
        self.cursor.clear();
        self.source.set_host_sample_rate(rate);
        if let Some(spec) = self.source.prepare_deferred() {
            self.cursor.set_spec(spec);
        }
        self.source.finish_deferred();
    }
}

impl<S, C: ReadChunk> Drop for Audio<S, C> {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.release_seek_lock();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_platform::{time::Duration, tokio::task::yield_runnable};
    use kithara_test_utils::kithara;

    use super::Audio;
    use crate::{
        ChunkOutcome,
        audio::core::read::source_end,
        mock::{prepared_audio, produced_audio},
    };

    #[kithara::test(native, tokio)]
    #[kithara::hang_watchdog]
    async fn lane_seek_events_publish_once_in_commit_order_without_open_seek_completion() {
        use crate::{AudioEvent, AudioSource, SeekLifecycleStage, SeekOutcome};

        let mut audio = prepared_audio().await;
        audio.warm_up();
        let mut events = audio.events::<AudioEvent>();
        audio.seek(Duration::ZERO).expect("open-time positioning");
        let chunk = produced_audio(&mut audio).await;
        let end = source_end(&chunk.meta, u64::from(chunk.meta.frames)).expect("source boundary");
        audio.commit_source_end(end, chunk.meta);
        audio.finish_deferred();
        while let Ok(envelope) = events.try_recv() {
            hang_tick!();
            hang_reset!();
            assert!(!matches!(envelope.event, AudioEvent::SeekComplete { .. }));
            assert!(!matches!(
                envelope.event,
                AudioEvent::SeekLifecycle {
                    stage: SeekLifecycleStage::OutputCommitted,
                    ..
                }
            ));
        }

        for target in [Duration::from_millis(20), Duration::from_millis(40)] {
            assert!(matches!(
                AudioSource::seek(&mut audio, target),
                Ok(SeekOutcome::Landed { target: accepted, .. }
                    | SeekOutcome::Pending { target: accepted, .. }) if accepted == target
            ));
            let chunk = produced_audio(&mut audio).await;
            audio.finish_deferred();
            let mut stages = Vec::new();
            while let Ok(envelope) = events.try_recv() {
                hang_tick!();
                hang_reset!();
                match envelope.event {
                    AudioEvent::SeekLifecycle { stage, .. } => stages.push(stage),
                    AudioEvent::SeekComplete { .. } => panic!("seek completed before admission"),
                    _ => {}
                }
            }
            assert_eq!(
                stages,
                [
                    SeekLifecycleStage::SeekRequest,
                    SeekLifecycleStage::SeekApplied
                ]
            );
            let end =
                source_end(&chunk.meta, u64::from(chunk.meta.frames)).expect("source boundary");
            audio.commit_source_end(end, chunk.meta);
            assert!(
                events.try_recv().is_err(),
                "commit is deferred until the shell flush"
            );
            audio.finish_deferred();
            assert!(matches!(events.try_recv().expect("output commit").event,
                AudioEvent::SeekLifecycle { stage: SeekLifecycleStage::OutputCommitted, location }
                    if location.variant == chunk.meta.variant_index
                        && location.segment_index == chunk.meta.segment_index));
            assert!(matches!(events.try_recv().expect("seek complete").event,
                AudioEvent::SeekComplete { position } if position == chunk.meta.timestamp));
            stages.push(SeekLifecycleStage::OutputCommitted);
            assert_eq!(
                stages,
                [
                    SeekLifecycleStage::SeekRequest,
                    SeekLifecycleStage::SeekApplied,
                    SeekLifecycleStage::OutputCommitted,
                ]
            );
            assert_eq!(audio.position(), chunk.meta.end_timestamp);
            audio.commit_source_end(end, chunk.meta);
            audio.finish_deferred();
            while let Ok(envelope) = events.try_recv() {
                hang_tick!();
                hang_reset!();
                assert!(!matches!(envelope.event, AudioEvent::SeekComplete { .. }));
                assert!(!matches!(
                    envelope.event,
                    AudioEvent::SeekLifecycle {
                        stage: SeekLifecycleStage::OutputCommitted,
                        ..
                    }
                ));
            }
        }
    }

    #[kithara::test(native, tokio)]
    async fn committed_progress_is_throttled_by_one_hundred_milliseconds() {
        use crate::{AudioEvent, AudioSource, SourceEnd};

        let mut audio = prepared_audio().await;
        audio.warm_up();
        let chunk = produced_audio(&mut audio).await;
        audio.finish_deferred();
        let mut events = audio.events::<AudioEvent>();
        audio
            .playhead
            .set_duration(Some(Duration::from_millis(1_000)));
        audio
            .playhead
            .set_decoded_frontier(Duration::from_millis(1_500));
        for millis in [10, 50, 110] {
            let mut meta = chunk.meta;
            meta.frames = 1;
            meta.end_timestamp = Duration::from_millis(millis);
            let frame = meta
                .spec
                .frame_at(meta.end_timestamp)
                .expect("committed frame");
            audio.commit_source_end(SourceEnd::new(frame, meta.spec.sample_rate), meta);
        }
        assert!(events.try_recv().is_err(), "progress is deferred");
        audio.finish_deferred();
        for expected in [10, 110] {
            assert!(matches!(events.try_recv().expect("progress").event,
                AudioEvent::PlaybackProgress { position_ms, total_ms: Some(1_000), buffered_ms: Some(1_000) }
                    if position_ms == expected));
        }
        assert!(
            events.try_recv().is_err(),
            "the middle commit stays throttled"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum Consumer {
        Lane,
        Chunks,
    }

    #[kithara::test(native, tokio)]
    #[case::render_lane(Consumer::Lane)]
    #[case::chunk_reader(Consumer::Chunks)]
    async fn the_end_of_track_publishes_the_final_committed_position(#[case] consumer: Consumer) {
        use crate::{AudioEvent, AudioSource, SeekOutcome};

        let mut audio = prepared_audio().await;
        audio.warm_up();
        let first = produced_audio(&mut audio).await;
        audio.finish_deferred();
        let duration = audio.duration().expect("WAV duration");
        let chunk = first.meta.end_timestamp - first.meta.timestamp;
        let target = duration - chunk * 3 / 2;
        assert!(matches!(
            AudioSource::seek(&mut audio, target),
            Ok(SeekOutcome::Landed { target: accepted, .. }
                | SeekOutcome::Pending { target: accepted, .. }) if accepted == target
        ));
        let mut events = audio.events::<AudioEvent>();
        drain_to_end(&mut audio, consumer).await;
        audio.finish_deferred();
        let mut published = Vec::new();
        while let Ok(envelope) = events.try_recv() {
            if let AudioEvent::PlaybackProgress { position_ms, .. } = envelope.event {
                published.push(position_ms);
            }
        }
        let end_ms = u64::try_from(audio.position().as_millis()).expect("position in millis");
        assert_eq!(
            published.last(),
            Some(&end_ms),
            "the throttled tail reaches observers: {published:?}"
        );
    }

    #[kithara::hang_watchdog]
    #[kithara::flash(io)]
    async fn drain_to_end<S: 'static>(audio: &mut Audio<S>, consumer: Consumer) {
        use crate::{AudioSource, Fetch, TrackStep};

        loop {
            hang_tick!();
            match consumer {
                Consumer::Lane => {
                    let _ = audio.prepare_deferred();
                    match audio.step_track() {
                        TrackStep::Produced(Fetch::Data { data, .. }) => {
                            let end = source_end(&data.meta, u64::from(data.meta.frames))
                                .expect("source boundary");
                            audio.commit_source_end(end, data.meta);
                            hang_reset!();
                        }
                        TrackStep::Produced(Fetch::NaturalEof) | TrackStep::Eof => return,
                        TrackStep::StateChanged | TrackStep::Blocked(_) => {}
                        _ => panic!("the WAV fixture plays to its end"),
                    }
                    audio.finish_deferred();
                }
                Consumer::Chunks => match audio.next_chunk().expect("chunk read") {
                    ChunkOutcome::Chunk(_) => {
                        hang_reset!();
                    }
                    ChunkOutcome::Eof { .. } => return,
                    ChunkOutcome::Pending { .. } => {}
                },
            }
            yield_runnable().await;
        }
    }
}
