use std::{
    future::poll_fn,
    marker::PhantomData,
    num::{NonZeroU32, NonZeroUsize},
    task::Poll,
};

use kithara::{
    abr::AbrHandle,
    audio::{
        Audio, AudioConfig, AudioControl, AudioRead, AudioReadError, AudioSession, ChunkOutcome,
        FailureSource, PendingReason, ReadOutcome, ResamplerBackend, SeekOutcome,
    },
    bufpool::HasPool,
    decode::{DecodeError, TrackMetadata},
    events::{EventBus, EventReceiver, EventSet},
    platform::time::Duration,
    play::{LoadRefusal, PlayWorker, TrackConfig},
    signal::{AudioChunk, AudioSpec, SegmentId},
    stream::{Stream, StreamType, WorkerWake},
    sync::SpeedCurve,
};
use kithara_command::{Batch, Outcome, Rejection, SendError, Sender, When};
use kithara_render::{
    Dispatched, DispatcherCommand, LaneCommand, LaneProtocol, LaneStart, LoadRequest, PcmPacket,
    PcmReceiver, ServiceClass,
};

use super::dispatcher::{LaneLoader, LaneOpen, ReleaseLane};

#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
pub async fn open_resource(
    config: &kithara::play::ResourceConfig<crate::bufpool_ext::TestPools>,
    worker: &PlayWorker<crate::bufpool_ext::TestPools>,
    producer: TrackConfig,
) -> Result<kithara::play::Resource, LoadRefusal> {
    let track = kithara::play::mock::resource_audio(config, worker.pools())?;
    let resource = match track {
        futures::future::Either::Left(track) => {
            kithara::play::Resource::from_reader(load_audio(worker, (track, producer)).await?, None)
        }
        futures::future::Either::Right(track) => {
            kithara::play::Resource::from_reader(load_audio(worker, (track, producer)).await?, None)
        }
    };
    Ok(resource)
}

struct SourceWake<S>(PlayWorker<S>);

impl<S: Send + Sync + 'static> WorkerWake for SourceWake<S> {
    delegate::delegate! {
        to self.0 {
            #[call(wake)]
            fn defer(&self);
            fn wake(&self);
        }
    }
}

pub async fn load_source_audio<T, B, S>(
    worker: &PlayWorker<S>,
    config: AudioConfig<T, B>,
) -> Result<Audio<Stream<T>>, DecodeError>
where
    T: StreamType<Events = EventBus>,
    B: Default + ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    Audio::prepare(
        config,
        kithara::platform::sync::Arc::new(SourceWake(worker.clone())),
        worker.pools().clone(),
    )
    .await
}

#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
pub struct PcmDeck {
    pub(super) _directory: kithara_test_utils::TestTempDir,
    source: kithara::queue::TrackSource<crate::bufpool_ext::TestPools>,
}

#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
impl PcmDeck {
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    pub fn new(mut reader: Box<dyn kithara::audio::AudioReader>) -> Self {
        use std::io::{Seek, SeekFrom, Write};

        let directory = kithara_test_utils::TestTempDir::new();
        let path = directory.path().join("deck.wav");
        let mut file =
            std::io::BufWriter::new(std::fs::File::create(&path).expect("create PCM deck WAV"));
        let spec = reader.spec();
        let block_align = spec.channels.checked_mul(4).expect("WAV block alignment");
        let byte_rate = spec
            .sample_rate
            .get()
            .checked_mul(u32::from(block_align))
            .expect("WAV byte rate");
        file.write_all(b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x03\0")
            .expect("write float WAV header");
        file.write_all(&spec.channels.to_le_bytes())
            .expect("write WAV channels");
        file.write_all(&spec.sample_rate.get().to_le_bytes())
            .expect("write WAV rate");
        file.write_all(&byte_rate.to_le_bytes())
            .expect("write WAV byte rate");
        file.write_all(&block_align.to_le_bytes())
            .expect("write WAV block alignment");
        file.write_all(&32u16.to_le_bytes())
            .expect("write WAV bit depth");
        file.write_all(b"data\0\0\0\0")
            .expect("write WAV data header");
        let mut samples = vec![0.0; usize::from(spec.channels) * 4096];
        let mut bytes = 0u32;
        loop {
            hang_tick!(format!("writing PCM fixture after {bytes} bytes"));
            match reader.read(&mut samples).expect("read PCM deck samples") {
                ReadOutcome::Frames { count, .. } => {
                    hang_reset!();
                    for sample in &samples[..count.get()] {
                        file.write_all(&sample.to_le_bytes())
                            .expect("write PCM sample");
                    }
                    let written = u32::try_from(count.get())
                        .expect("WAV sample count")
                        .checked_mul(4)
                        .expect("WAV sample bytes");
                    bytes = bytes.checked_add(written).expect("PCM deck fits RIFF");
                    if count.get() > 0 {
                        hang_reset!();
                    }
                }
                ReadOutcome::Pending { .. } => {
                    panic!("PCM deck reader must provide samples synchronously");
                }
                ReadOutcome::Eof { .. } => break,
            }
        }
        file.seek(SeekFrom::Start(4)).expect("seek RIFF size");
        file.write_all(&bytes.checked_add(36).expect("RIFF length").to_le_bytes())
            .expect("write RIFF size");
        file.seek(SeekFrom::Start(40)).expect("seek WAV data size");
        file.write_all(&bytes.to_le_bytes())
            .expect("write WAV data size");
        file.flush().expect("flush PCM deck WAV");
        Self {
            _directory: directory,
            source: kithara::queue::TrackSource::Uri(
                path.to_str().expect("UTF-8 test WAV path").to_owned(),
            ),
        }
    }

    pub fn source(&self) -> kithara::queue::TrackSource<crate::bufpool_ext::TestPools> {
        self.source.clone()
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct LaneAudio<T, S> {
    worker: PlayWorker<S>,
    release: ReleaseLane,
    block_on_underrun: bool,
    sender: Sender<LaneProtocol>,
    pcm: PcmReceiver,
    playhead: kithara::platform::sync::Arc<dyn kithara::stream::PlayheadRead>,
    metadata: TrackMetadata,
    abr: Option<AbrHandle>,
    bus: EventBus,
    #[field(get, copy)]
    segment: SegmentId,
    speed: SpeedCurve,
    ready: Option<SegmentId>,
    #[field(get, copy)]
    committed_segment: Option<SegmentId>,
    chunk: Option<Box<AudioChunk>>,
    offset: usize,
    failure: Option<FailureSource>,
    eof: bool,
    marker: PhantomData<fn() -> T>,
}

pub async fn load_audio<T, B, S>(
    worker: &PlayWorker<S>,
    config: (AudioConfig<T, B>, TrackConfig),
) -> Result<LaneAudio<Stream<T>, S>, LoadRefusal>
where
    T: StreamType<Events = EventBus>,
    T::Config: Send + 'static,
    B: Default + ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut loader = LaneLoader::new(worker)?;
    loader.load(config).await
}

impl<T, B, S> LaneLoader<T, B, S>
where
    T: StreamType<Events = EventBus>,
    B: Default + ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(3), ctx = String)]
    pub async fn load(
        &mut self,
        (audio, config): (AudioConfig<T, B>, TrackConfig),
    ) -> Result<LaneAudio<Stream<T>, S>, LoadRefusal> {
        let worker = &self.worker;
        let bus = T::event_bus(audio.stream())
            .or_else(|| audio.bus().cloned())
            .unwrap_or_default();
        let start = LaneStart::new(config.warp().speed(), config.warp().controls());
        let speed = start.speed.clone();
        let (sender, inbox) = worker.lane_channel();
        let block_on_underrun = config.block_on_underrun();
        let config = kithara_render::mock::with_blocking_reads(config);
        let seq = self
            .owner
            .lock()
            .sender
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: vec![DispatcherCommand::Load(Box::new(LoadRequest {
                        class: ServiceClass::Warm,
                        item: LaneOpen {
                            worker: worker.clone(),
                            config: (audio, config),
                        },
                        position: Duration::ZERO,
                        start,
                        inbox,
                    }))],
                },
            )
            .map_err(|error| {
                LoadRefusal::Open(DecodeError::audio_stream(
                    "test lane load",
                    format!("{error:?}"),
                ))
            })?;
        worker.wake();
        let receipt = {
            let budget = __hang_detector.remaining();
            let answered = poll_fn(|context| {
                hang_tick!(format!("dispatcher load {seq:?} has no answer"));
                let mut owner = self.owner.lock();
                let loads = &mut owner.sender;
                loads.hold(context.waker().clone());
                let found = loads.receipts().find(|receipt| {
                    hang_tick!(format!("dispatcher load {seq:?} awaits its receipt"));
                    receipt.seq() == seq
                });
                drop(owner);
                found.map_or(Poll::Pending, Poll::Ready)
            });
            let answered = kithara::platform::time::timeout(budget, answered).await;
            answered.unwrap_or_else(|_| {
                hang_tick!(format!("dispatcher load {seq:?} has no answer"));
                panic!("dispatcher load {seq:?} has no answer");
            })
        };
        hang_reset!();
        self.owner.lock().sender.release();
        let (outcome, _) = receipt.into();
        let loaded = match outcome {
            Outcome::Applied {
                data: Dispatched::Loaded(loaded),
                ..
            } => loaded,
            Outcome::Rejected(Rejection::Refused(refusal)) => return Err(refusal),
            outcome => panic!("unexpected load receipt: {outcome:?}"),
        };
        let lane = loaded.lane;
        let loads = self.owner.clone();
        let release_worker = worker.clone();
        Ok(LaneAudio {
            worker: worker.clone(),
            release: Box::new(move || {
                let result = loads.lock().sender.send(
                    When::Next,
                    Batch {
                        basis: Vec::new(),
                        commands: vec![DispatcherCommand::Release(lane)],
                    },
                );
                match result {
                    Ok(_) => release_worker.wake(),
                    Err(SendError::Closed(_)) => {}
                    Err(error) => panic!("release test reader lane: {error:?}"),
                }
            }),
            block_on_underrun,
            sender,
            pcm: loaded.opened.receiver,
            playhead: loaded.opened.playhead,
            metadata: loaded.opened.metadata,
            abr: loaded.opened.abr,
            bus,
            segment: SegmentId::FIRST,
            speed,
            ready: Some(SegmentId::FIRST),
            committed_segment: None,
            chunk: None,
            offset: 0,
            failure: None,
            eof: false,
            marker: PhantomData,
        })
    }
}

impl<T, S> Drop for LaneAudio<T, S> {
    fn drop(&mut self) {
        (self.release)();
    }
}

#[kithara_test_utils::kithara::flash(true)]
pub async fn wait_for_preload<T, S>(audio: &mut LaneAudio<T, S>, label: &str) {
    audio.wait_ready(label).await;
}

pub fn with_blocking_reads<T, S>(mut audio: LaneAudio<T, S>) -> LaneAudio<T, S> {
    audio.block_on_underrun = true;
    audio
}

impl<T, S> LaneAudio<T, S> {
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    fn service(&mut self) {
        while matches!(
            self.pcm.peek(),
            Some(PcmPacket::Chunk(chunk)) if chunk.meta.segment != self.segment
        ) {
            hang_tick!(format!("discarding PCM before segment {:?}", self.segment));
            let packet = self.pcm.pop().expect("peeked stale packet");
            self.pcm.recycle(packet).expect("recycle stale packet");
            hang_reset!();
        }
        for receipt in self.sender.receipts() {
            hang_tick!(format!("settling test lane segment {:?}", self.segment));
            hang_reset!();
            if let Outcome::Applied { data, .. } = receipt.outcome() {
                if data.ready == Some(self.segment) {
                    self.ready = data.ready;
                }
            } else {
                panic!("lane command rejected: {:?}", receipt.outcome());
            }
        }
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    async fn wait_ready(&mut self, label: &str) {
        // WHY: PCM preparation is produced by a real worker thread.
        let _real_io = kithara::platform::flash::real_io();
        let budget = __hang_detector.remaining();
        let ready = poll_fn(|context| {
            hang_tick!(format!(
                "{label}: lane waits for segment {:?}",
                self.segment
            ));
            self.sender.hold(context.waker().clone());
            self.service();
            if self.ready == Some(self.segment) {
                Poll::Ready(())
            } else {
                assert!(
                    !self.pcm.is_closed(),
                    "{label}: lane closed before segment preload"
                );
                Poll::Pending
            }
        });
        if kithara::platform::time::timeout(budget, ready)
            .await
            .is_err()
        {
            let queued_segment = self.pcm.peek().map(|packet| match packet {
                PcmPacket::Chunk(chunk) => chunk.meta.segment,
                PcmPacket::Failed { segment, .. } => *segment,
            });
            tracing::error!(
                segment = self.segment.get(),
                ready_segment = ?self.ready,
                ?queued_segment,
                decoded_frontier = ?self.pcm.decoded_frontier(),
                cached_span = ?self.playhead.cached(),
                closed = self.pcm.is_closed(),
                "test lane preload timed out"
            );
            hang_tick!(format!(
                "{label}: lane waits for segment {:?}",
                self.segment
            ));
            panic!("{label}: lane waits for segment {:?}", self.segment);
        }
        hang_reset!();
        self.sender.release();
    }

    pub fn current_segment_ready(&mut self) -> bool {
        self.service();
        self.ready == Some(self.segment)
    }

    pub fn events<E: EventSet>(&self) -> EventReceiver<E> {
        self.bus.subscribe()
    }

    fn send(&mut self, command: LaneCommand) -> Result<(), AudioReadError> {
        self.sender
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: vec![command],
                },
            )
            .map_err(|error| {
                DecodeError::audio_stream("test lane command", format!("{error:?}"))
            })?;
        self.worker.wake();
        Ok(())
    }

    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    fn pull(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        self.service();
        if let Some(source) = self.failure {
            return Err(AudioReadError::Stream {
                what: "read test lane",
                source,
            });
        }
        if !self.block_on_underrun
            && self.ready != Some(self.segment)
            && !matches!(self.pcm.peek(), Some(PcmPacket::Failed { .. }))
        {
            return Ok(ChunkOutcome::Pending {
                reason: PendingReason::Buffering,
                position: self.pcm.position(),
            });
        }
        if self.eof {
            return Ok(ChunkOutcome::Eof {
                position: self.pcm.position(),
            });
        }
        loop {
            hang_tick!(format!("reading test lane segment {:?}", self.segment));
            let Some(packet) = self.pcm.pop() else {
                if self.pcm.is_closed() {
                    return Err(AudioReadError::Stream {
                        what: "read test lane",
                        source: FailureSource::ChannelClosed,
                    });
                }
                if self.block_on_underrun {
                    kithara_render::mock::wait_for_packet(&self.pcm);
                    if self.pcm.peek().is_some() || self.pcm.is_closed() {
                        hang_reset!();
                    }
                    continue;
                }
                return Ok(ChunkOutcome::Pending {
                    reason: PendingReason::Buffering,
                    position: self.pcm.position(),
                });
            };
            hang_reset!();
            match packet {
                PcmPacket::Chunk(chunk) if chunk.meta.segment == self.segment => {
                    if chunk.meta.end_of_track {
                        self.pcm.set_position(chunk.meta.timestamp);
                        self.pcm
                            .recycle(PcmPacket::Chunk(chunk))
                            .expect("recycle EOF packet");
                        self.eof = true;
                        return Ok(ChunkOutcome::Eof {
                            position: self.pcm.position(),
                        });
                    }
                    return Ok(ChunkOutcome::Chunk(chunk));
                }
                PcmPacket::Failed { failure, .. } => {
                    let source = if self.segment != SegmentId::FIRST
                        && self.committed_segment != Some(self.segment)
                    {
                        FailureSource::ProducerAfterSeek { failure }
                    } else {
                        FailureSource::Producer { failure }
                    };
                    self.failure = Some(source);
                    return Err(AudioReadError::Stream {
                        what: "read test lane",
                        source,
                    });
                }
                packet @ PcmPacket::Chunk(_) => {
                    self.pcm.recycle(packet).expect("return stale packet");
                    hang_reset!();
                }
            }
        }
    }
}

impl<T, S> AudioRead for LaneAudio<T, S> {
    delegate::delegate! {
        to self.pcm {
            fn spec(&self) -> AudioSpec;
            fn position(&self) -> Duration;
            fn decoded_frontier(&self) -> Duration;
        }
        to self.playhead {
            #[call(cached)]
            fn cached_span(&self) -> Duration;
        }
    }

    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        if let Some(mut chunk) = self.chunk.take() {
            let channels = usize::from(chunk.meta.spec.channels);
            let skipped = self.offset / channels;
            chunk.samples.drain(..self.offset);
            chunk.meta.timestamp = chunk
                .meta
                .source_span
                .and_then(|span| span.position_at(skipped as u64))
                .unwrap_or_else(|| {
                    chunk.meta.timestamp
                        + chunk
                            .meta
                            .spec
                            .duration_for(skipped as u64)
                            .expect("packet offset duration")
                });
            chunk.meta.source_span = chunk.meta.source_span.and_then(|span| {
                span.for_output_range(skipped as u64..u64::from(chunk.meta.frames))
            });
            chunk.meta.frame_offset += skipped as u64;
            chunk.meta.lane_frame += skipped as u64;
            chunk.meta.frames -= skipped as u32;
            self.offset = 0;
            self.committed_segment = Some(chunk.meta.segment);
            self.pcm.set_position(
                chunk
                    .meta
                    .source_span
                    .and_then(|span| span.position_at(u64::from(chunk.meta.frames)))
                    .unwrap_or_else(|| {
                        chunk.meta.timestamp
                            + chunk
                                .meta
                                .spec
                                .duration_for(u64::from(chunk.meta.frames))
                                .expect("packet duration")
                    }),
            );
            return Ok(ChunkOutcome::Chunk(chunk));
        }
        let outcome = self.pull()?;
        if let ChunkOutcome::Chunk(chunk) = &outcome {
            self.committed_segment = Some(chunk.meta.segment);
            self.pcm.set_position(
                chunk
                    .meta
                    .source_span
                    .and_then(|span| span.position_at(u64::from(chunk.meta.frames)))
                    .unwrap_or_else(|| {
                        chunk.meta.timestamp
                            + chunk
                                .meta
                                .spec
                                .duration_for(u64::from(chunk.meta.frames))
                                .expect("packet duration")
                    }),
            );
        }
        Ok(outcome)
    }

    fn read(&mut self, output: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
        if self.chunk.is_none() {
            match self.pull()? {
                ChunkOutcome::Chunk(chunk) => {
                    self.chunk = Some(chunk);
                    self.offset = 0;
                }
                ChunkOutcome::Pending { reason, position } => {
                    return Ok(ReadOutcome::Pending { reason, position });
                }
                ChunkOutcome::Eof { position } => return Ok(ReadOutcome::Eof { position }),
            }
        }
        let chunk = self.chunk.as_ref().expect("a current packet");
        let channels = usize::from(chunk.meta.spec.channels);
        let count = output.len().min(chunk.samples.len() - self.offset) / channels * channels;
        let Some(count) = NonZeroUsize::new(count) else {
            return Ok(ReadOutcome::Pending {
                reason: PendingReason::Buffering,
                position: self.pcm.position(),
            });
        };
        let start = self.offset / channels;
        output[..count.get()]
            .copy_from_slice(&chunk.samples[self.offset..self.offset + count.get()]);
        self.offset += count.get();
        let end = self.offset / channels;
        let source_span = chunk
            .meta
            .source_span
            .and_then(|span| span.for_output_range(start as u64..end as u64));
        let position = chunk
            .meta
            .source_span
            .and_then(|span| span.position_at(end as u64))
            .unwrap_or_else(|| {
                chunk.meta.timestamp
                    + chunk
                        .meta
                        .spec
                        .duration_for(end as u64)
                        .expect("packet duration")
            });
        self.committed_segment = Some(chunk.meta.segment);
        self.pcm.set_position(position);
        if self.offset == chunk.samples.len() {
            let chunk = self.chunk.take().expect("consumed packet");
            self.pcm
                .recycle(PcmPacket::Chunk(chunk))
                .expect("recycle consumed packet");
        }
        Ok(ReadOutcome::Frames {
            count,
            position,
            source_span,
        })
    }

    fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError> {
        let channels = usize::from(self.spec().channels);
        let frames = output.first().map_or(0, |plane| plane.len());
        for (channel, plane) in output.iter().enumerate().skip(1) {
            if plane.len() != frames {
                return Err(
                    DecodeError::from(kithara::signal::SignalError::ChannelFrames {
                        channel,
                        expected: frames,
                        actual: plane.len(),
                    })
                    .into(),
                );
            }
        }
        let mut samples = vec![0.0; frames * channels];
        match self.read(&mut samples)? {
            ReadOutcome::Frames {
                count,
                position,
                source_span,
            } => {
                for (frame, samples) in samples[..count.get()].chunks_exact(channels).enumerate() {
                    for (channel, plane) in output.iter_mut().enumerate() {
                        plane[frame] = samples.get(channel).copied().unwrap_or(samples[0]);
                    }
                }
                Ok(ReadOutcome::Frames {
                    count: NonZeroUsize::new(count.get() / channels).expect("whole frames"),
                    position,
                    source_span,
                })
            }
            outcome => Ok(outcome),
        }
    }
}

impl<T, S> AudioSession for LaneAudio<T, S> {
    fn media_origin(&self) -> Option<Duration> {
        match self.chunk.as_ref() {
            Some(chunk) => chunk.meta.media_origin,
            None => self.pcm.media_origin(),
        }
    }

    fn visible_origin(&self) -> Option<Duration> {
        match self.chunk.as_ref() {
            Some(chunk) => chunk.meta.visible_origin,
            None => self.pcm.visible_origin(),
        }
    }

    delegate::delegate! {
        to self.playhead {
            fn duration(&self) -> Option<Duration>;
        }
    }

    fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }

    fn abr_handle(&self) -> Option<AbrHandle> {
        self.abr.clone()
    }

    fn event_bus(&self) -> &EventBus {
        &self.bus
    }
    fn is_preloaded(&self) -> bool {
        self.ready == Some(self.segment)
    }
}

impl<T, S> AudioControl for LaneAudio<T, S> {
    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        let segment = self.segment.next();
        self.send(LaneCommand::Segment {
            id: segment,
            from: position,
            speed: self.speed.clone(),
        })?;
        self.segment = segment;
        self.ready = None;
        self.eof = false;
        if let Some(chunk) = self.chunk.take() {
            self.pcm
                .recycle(PcmPacket::Chunk(chunk))
                .expect("recycle before seek");
        }
        self.offset = 0;
        match self.duration() {
            Some(duration) if position >= duration => Ok(SeekOutcome::PastEof {
                target: position,
                duration,
            }),
            _ => Ok(SeekOutcome::Landed {
                target: position,
                landed_at: position,
            }),
        }
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        let segment = self.segment.next();
        self.send(LaneCommand::SetHostRate { id: segment, rate })
            .expect("set test lane rate");
        self.segment = segment;
        self.ready = None;
        if let Some(chunk) = self.chunk.take() {
            self.pcm
                .recycle(PcmPacket::Chunk(chunk))
                .expect("recycle before rate change");
        }
        self.offset = 0;
        self.eof = false;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara::{audio::TrackFailureKind, play::PlayWorkerConfig};
    use kithara_render::mock::PacketRing;

    use super::*;
    use crate::bufpool_ext::pools;

    #[kithara_test_utils::kithara::test(native, tokio)]
    async fn stale_source_failure_remains_terminal_after_seek_with_an_open_producer() {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let (sender, _inbox) = worker.lane_channel();
        let spec = AudioSpec::new(2, NonZeroU32::new(48_000).expect("sample rate"));
        let mut ring = PacketRing::new(spec, Duration::from_secs(1), 4);
        let mut audio = LaneAudio::<(), _> {
            worker,
            release: Box::new(|| {}),
            block_on_underrun: false,
            sender,
            pcm: ring.receiver.take().expect("PCM consumer"),
            playhead: ring.playhead(),
            metadata: TrackMetadata::default(),
            abr: None,
            bus: EventBus::default(),
            segment: SegmentId::FIRST,
            speed: SpeedCurve::Constant(1.0),
            ready: Some(SegmentId::FIRST),
            committed_segment: None,
            chunk: None,
            offset: 0,
            failure: None,
            eof: false,
            marker: PhantomData,
        };
        ring.push(PcmPacket::Failed {
            segment: SegmentId::FIRST,
            failure: TrackFailureKind::SourceCancelled,
        });
        audio
            .seek(Duration::from_millis(10))
            .expect("seek is admitted");
        for _ in 0..2 {
            let result = audio.pull();
            assert!(
                matches!(
                    &result,
                    Err(AudioReadError::Stream {
                        source: FailureSource::ProducerAfterSeek {
                            failure: TrackFailureKind::SourceCancelled,
                        },
                        ..
                    })
                ),
                "a stale terminal failure must survive a seek: {result:?}"
            );
        }
        assert!(!audio.pcm.is_closed(), "the producer remains open");
    }
}
