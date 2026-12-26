use std::{
    io::{Error as IoError, Seek, SeekFrom},
    num::NonZeroU32,
    sync::atomic::AtomicU64,
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_decode::{Decoder, DecoderConfig, DecoderFactory, DecoderResamplerConfig};
use kithara_events::{DeferredBus, EventBus, EventReceiver, EventSet};
use kithara_platform::{
    CancelScope,
    sync::Arc,
    time::Duration,
    tokio::{runtime::Handle, task::spawn_blocking},
};
use kithara_resampler::ResamplerBackend;
use kithara_stream::{MediaInfo, OpenedReader, Stream, StreamType, WorkerWake};
use kithara_test_utils::kithara;

use super::{
    core::{Audio, AudioContext},
    event::{
        DecoderChangedEventData, decoder_changed_event, decoder_gapless_event, resampler_events,
    },
};
use crate::{
    AudioConfig, AudioDecoderConfig, AudioSession, DecodeError, DecoderChangeCause, FrameDomain,
    pipeline::{
        decode::{
            DecoderGeneration,
            core::{ActiveDecode, DecoderFactory as StreamDecoderFactory},
        },
        gapless::visible_duration,
        source::{SourceDecoderConfig, StreamAudioSource},
        stream::shared::SharedStream,
    },
};

#[derive_where::derive_where(Clone; B: Clone)]
struct DecoderDeps<B, S> {
    decoder: AudioDecoderConfig<B>,
    pools: PoolRegion<S>,
}

impl<B: Default + ResamplerBackend, S> DecoderDeps<B, S> {
    fn publish_initial_events(
        &self,
        bus: &EventBus,
        info: Option<&MediaInfo>,
        decoder: &dyn Decoder,
        duration: Option<Duration>,
        rate: Option<NonZeroU32>,
    ) {
        let spec = decoder.spec();
        let track_info = decoder.track_info();
        let codec = decoder.codec().or_else(|| info.and_then(|info| info.codec));
        bus.publish(decoder_changed_event(DecoderChangedEventData {
            media_info: info,
            codec,
            spec,
            track_info: &track_info,
            duration,
            backend: self.decoder.backend(),
            cause: DecoderChangeCause::Initial,
            base_offset: 0,
        }));
        if let Some(event) = decoder_gapless_event(codec, spec, &track_info, FrameDomain::Output) {
            bus.publish(event);
        }
        if let Some(host_rate) = rate {
            let (conversion, playback) = resampler_events(
                decoder.native_sample_rate(),
                spec,
                host_rate,
                self.decoder.resampler_backend_name(),
            );
            bus.publish(conversion);
            bus.publish(playback);
        }
    }

    fn resampler_config(&self, rate: Option<NonZeroU32>) -> Option<DecoderResamplerConfig<B>> {
        self.decoder.build_resampler_config(rate)
    }
}

impl<T: StreamType<Events = EventBus>> Audio<Stream<T>> {
    #[must_use]
    pub fn event_bus(&self) -> &EventBus {
        AudioSession::event_bus(self)
    }

    #[must_use]
    pub fn events<E: EventSet>(&self) -> EventReceiver<E> {
        self.event_bus().subscribe()
    }

    /// # Errors
    /// Returns a source, decoder, or buffer-pool setup failure.
    pub async fn prepare<B, S>(
        config: AudioConfig<T, B>,
        wake: Arc<dyn WorkerWake>,
        pools: PoolRegion<S>,
    ) -> Result<Self, DecodeError>
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        let runtime = Handle::try_current().map_err(|error| DecodeError::Io {
            source: IoError::other(error),
        })?;
        let AudioConfig {
            hint,
            media_info: user_info,
            observer,
            decoder,
            host_sample_rate: rate,
            stream: stream_config,
            bus: configured_bus,
            cancel: configured_cancel,
            ..
        } = config;
        let cancel = CancelScope::new(configured_cancel).token();
        let bus = resolve_event_bus::<T>(&stream_config, configured_bus);
        let mut stream = create_stream_with_probe::<T>(stream_config).await?;
        stream.set_worker_wake(Arc::clone(&wake));
        let activity = stream.activity();
        let writer = stream.take_activity_writer();
        let playhead = stream.playhead_write();
        let info = merge_user_and_stream_media_info(user_info.clone(), stream.media_info());
        let shared = SharedStream::new(stream);
        let deps = DecoderDeps {
            decoder,
            pools: pools.clone(),
        };
        let reader = shared.open_initial_reader();
        reader.control().set_worker_wake(Arc::clone(&wake));
        let gate = reader.construction_gate();
        let factory = create_decoder_factory(&deps, user_info, hint, shared.variant_control());
        let initial = create_initial_decoder(reader, info.clone(), factory.clone(), rate).await?;
        let spec = initial.spec();
        let metadata = initial.metadata();
        let codec = info.as_ref().and_then(|info| info.codec);
        let profile = initial.gapless_profile(codec);
        let mode = deps.decoder.gapless_mode();
        let visible_origin = initial.initial_pcm_origin().and_then(|origin| {
            crate::pipeline::gapless::visible_origin(origin.position(), profile, mode)
        });
        if let Some(duration) = initial.duration().and_then(|declared| {
            visible_duration(
                Some(declared),
                profile,
                mode,
                visible_origin,
                initial.media_origin(),
            )
        }) {
            playhead.set_duration(Some(duration));
        }
        let duration = playhead.duration();
        deps.publish_initial_events(&bus, info.as_ref(), initial.as_ref(), duration, rate);
        let generation =
            DecoderGeneration::new(initial, info, 0, gate, None, deps.decoder.gapless_mode())
                .with_encoder_delays(Some(Arc::clone(factory.encoder_delays())));
        let decode = ActiveDecode::new(generation, deps.decoder.gapless_mode(), observer, &pools)
            .map_err(|error| DecodeError::Io {
            source: IoError::other(error),
        })?;
        let abr = shared.abr_handle();
        let emit = Arc::new(DeferredBus::new(
            bus.clone(),
            crate::consts::AUDIO_EVENT_CAPACITY,
        ));
        let source = StreamAudioSource::new(
            shared,
            decode,
            SourceDecoderConfig {
                factory,
                runtime,
                host_rate: rate,
                backend: deps.decoder.backend(),
                playback_resampler_backend: deps.decoder.resampler_backend_name(),
            },
            Arc::clone(&emit),
            wake,
        );
        Ok(Self::new(
            Box::new(source),
            AudioContext {
                playhead,
                emit,
                metadata,
                abr,
                activity,
                activity_writer: writer,
                cancel,
            },
            spec,
        ))
    }
}

fn create_decoder_factory<B, S>(
    deps: &DecoderDeps<B, S>,
    user_info: Option<MediaInfo>,
    hint: Option<String>,
    variants: Option<Arc<dyn kithara_stream::VariantControl>>,
) -> StreamDecoderFactory
where
    B: Default + ResamplerBackend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let configured = user_info.clone();
    let deps = deps.clone();
    StreamDecoderFactory::new(
        move |mut reader, info, rate| {
            let byte_len = reader.byte_len().unwrap_or(0);
            let config = DecoderConfig::builder()
                .backend(deps.decoder.backend())
                .byte_len_handle(Arc::new(AtomicU64::new(byte_len)))
                .pools(deps.pools.clone())
                .maybe_byte_map(reader.byte_map())
                .maybe_construction_gate(reader.construction_gate())
                .reader_control(reader.control())
                .maybe_hooks(reader.take_event_sink())
                .maybe_resampler(deps.resampler_config(rate))
                .build();
            let info = merge_user_and_stream_media_info(user_info.clone(), info);
            let source = reader.into_inner();
            match info {
                Some(info) => DecoderFactory::create_from_media_info(source, &info, config),
                None => DecoderFactory::create_with_probe(source, hint.as_deref(), config),
            }
        },
        configured,
    )
    .with_variants(variants)
}

async fn create_initial_decoder(
    reader: OpenedReader,
    info: Option<MediaInfo>,
    factory: StreamDecoderFactory,
    rate: Option<NonZeroU32>,
) -> Result<Box<dyn Decoder>, DecodeError> {
    let gate = reader.construction_gate();
    if let Some(gate) = &gate {
        gate.arm();
    }
    let open_span = tracing::debug_span!(
        "initial_decoder",
        byte_len = reader.byte_len().unwrap_or(0),
        open_id = tracing::field::Empty,
    );
    if let Some(id) = open_span.id() {
        open_span.record("open_id", id.into_u64());
    }
    tracing::debug!(parent: &open_span, phase = "factory_queued");
    let factory_span = open_span.clone();
    let built = spawn_blocking(move || {
        let _entered = factory_span.enter();
        tracing::debug!(phase = "factory_entered");
        let result = factory.create(reader, info, rate);
        tracing::debug!(phase = "factory_returned", succeeded = result.is_ok());
        result
    })
    .await;
    tracing::debug!(parent: &open_span, phase = "factory_joined", succeeded = built.is_ok());
    if let Some(gate) = &gate {
        gate.disarm();
    }
    built.map_err(|error| DecodeError::Io {
        source: IoError::other(format!("decoder task panicked: {error}")),
    })?
}

async fn create_stream_with_probe<T>(stream_config: T::Config) -> Result<Stream<T>, DecodeError>
where
    T: StreamType,
{
    // Payload, not text: callers classify the transport failure behind a failed open.
    let stream = Stream::<T>::new(stream_config)
        .await
        .map_err(|error| DecodeError::Io {
            source: IoError::other(error),
        })?;
    kithara::probe_event!(source_opened);
    probe(stream).await
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::io::Error as IoError;

    use kithara_platform::tokio::task::spawn_blocking;

    use super::{DecodeError, Stream, StreamType, probe_blocking};

    pub(super) async fn probe<T>(stream: Stream<T>) -> Result<Stream<T>, DecodeError>
    where
        T: StreamType,
    {
        spawn_blocking(move || probe_blocking(stream))
            .await
            .map_err(|error| DecodeError::Io {
                source: IoError::other(format!("probe task panicked: {error}")),
            })?
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use super::{DecodeError, Stream, StreamType, probe_blocking};

    pub(super) async fn probe<T>(stream: Stream<T>) -> Result<Stream<T>, DecodeError>
    where
        T: StreamType,
    {
        probe_blocking(stream)
    }
}

use platform::probe;

fn probe_blocking<T>(mut stream: Stream<T>) -> Result<Stream<T>, DecodeError>
where
    T: StreamType,
{
    kithara::probe_event!(stream_probe_entered);
    stream
        .seek(SeekFrom::Start(0))
        .map_err(|source| DecodeError::Io { source })?;
    Ok(stream)
}

fn resolve_event_bus<T>(stream_config: &T::Config, configured: Option<EventBus>) -> EventBus
where
    T: StreamType<Events = EventBus>,
{
    T::event_bus(stream_config)
        .or(configured)
        .unwrap_or_default()
}

const fn merge_media_info(mut user: MediaInfo, stream: &MediaInfo) -> MediaInfo {
    if user.codec.is_none() {
        user.codec = stream.codec;
    }
    if user.container.is_none() {
        user.container = stream.container;
    }
    if user.channels.is_none() {
        user.channels = stream.channels;
    }
    if user.sample_rate.is_none() {
        user.sample_rate = stream.sample_rate;
    }
    if user.variant_index.is_none() {
        user.variant_index = stream.variant_index;
    }
    user
}

const fn merge_user_and_stream_media_info(
    user: Option<MediaInfo>,
    stream: Option<MediaInfo>,
) -> Option<MediaInfo> {
    match (user, stream) {
        (Some(user), Some(stream)) => Some(merge_media_info(user, &stream)),
        (Some(user), None) => Some(user),
        (None, stream) => stream,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_file::{File, FileConfig, FileSrc};
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::mock::NoopWorkerWake;
    #[cfg(all(feature = "symphonia", feature = "resample-rubato"))]
    use kithara_stream::{AudioCodec, ContainerFormat};
    use kithara_test_fixtures::assets;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::{TestPools, pools};
    #[cfg(all(feature = "symphonia", feature = "resample-rubato"))]
    use crate::{
        AudioEvent, AudioSource, DecoderEvent, ResamplerKind, RubatoBackend, mock::produced_audio,
    };

    #[kithara::test(native, tokio, timeout(Long), cfg(feature = "symphonia"))]
    async fn initial_decoder_preserves_a_resident_wavs_pcm() {
        use std::io::Cursor;

        use kithara_decode::{DecoderBackend, DecoderChunkOutcome};
        use kithara_stream::{ConstructionGate, ReaderControl};

        let bytes = assets::fixed_constant_wav_cd_half_1024().bytes();
        let info = MediaInfo::try_from(bytes).expect("WAV container");
        let reader = OpenedReader::new(
            Cursor::new(bytes),
            Some(u64::try_from(bytes.len()).expect("fixture byte length")),
            None,
            Some(ConstructionGate::default()),
            ReaderControl::new(None),
            None,
        );
        let deps = DecoderDeps {
            decoder: AudioDecoderConfig::<NoResamplerBackend>::builder()
                .backend(DecoderBackend::Symphonia)
                .build(),
            pools: pools(),
        };
        let factory = create_decoder_factory(&deps, None, Some("wav".to_owned()), None);
        let mut decoder = create_initial_decoder(reader, Some(info), factory, None)
            .await
            .expect("resident WAV decoder");
        spawn_blocking(move || {
            assert_eq!(decoder.spec().sample_rate.get(), 44_100);
            assert_eq!(decoder.spec().channels(), 2);
            let mut frames = 0;
            loop {
                match decoder.next_chunk().expect("resident PCM") {
                    DecoderChunkOutcome::Chunk(chunk) => {
                        assert_eq!(chunk.meta.frame_offset, frames);
                        assert_eq!(
                            chunk.samples.len(),
                            usize::try_from(chunk.meta.frames).expect("chunk frame count") * 2
                        );
                        assert!(chunk.samples.iter().all(|sample| *sample == 0.5));
                        frames += u64::from(chunk.meta.frames);
                    }
                    DecoderChunkOutcome::Pending(reason) => {
                        panic!("resident WAV pending: {reason:?}")
                    }
                    DecoderChunkOutcome::Advanced => continue,
                    DecoderChunkOutcome::Eof => break,
                }
            }
            assert_eq!(frames, 1_024);
        })
        .await
        .expect("resident decoder owning thread");
    }

    #[kithara::test(
        native,
        tokio,
        timeout(Long),
        cfg(all(feature = "symphonia", feature = "resample-rubato"))
    )]
    async fn local_wav_reports_codec_and_one_conversion_on_open_and_route_change() {
        const FIRST_RATE: u32 = 48_000;
        const NEXT_RATE: u32 = 32_000;

        let pools = pools();
        let bus = EventBus::default();
        let mut decoder = bus.subscribe::<DecoderEvent>();
        let mut playback = bus.subscribe::<AudioEvent>();
        let path = assets::audio_wav_frames_44100()
            .path()
            .expect("local WAV fixture");
        let stream = FileConfig::for_src(FileSrc::Local(path))
            .store(AssetStore::builder(pools.clone()).build())
            .events(bus)
            .build();
        let config = AudioConfig::<File<TestPools>, RubatoBackend>::for_stream(stream)
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(kithara_decode::DecoderBackend::Symphonia)
                    .build(),
            )
            .host_sample_rate(NonZeroU32::new(FIRST_RATE).expect("host rate"))
            .build();
        let mut audio = Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
            .await
            .expect("prepare WAV");
        for rate in [FIRST_RATE, NEXT_RATE] {
            audio.set_host_sample_rate(NonZeroU32::new(rate).expect("host rate"));
            let chunk = produced_audio(&mut audio).await;
            audio.finish_deferred();
            assert_eq!(chunk.spec().sample_rate.get(), rate);
            let mut changes = Vec::new();
            let mut conversions = Vec::new();
            while let Ok(envelope) = decoder.try_recv() {
                match envelope.event {
                    DecoderEvent::DecoderChanged {
                        codec, container, ..
                    } => {
                        changes.push((codec, container));
                    }
                    DecoderEvent::ResamplerConfigured {
                        backend,
                        input_rate,
                        output_rate,
                        bypassed,
                        ..
                    } => {
                        conversions.push((backend, input_rate, output_rate, bypassed));
                    }
                    _ => {}
                }
            }
            assert_eq!(
                changes,
                [(Some(AudioCodec::Pcm), Some(ContainerFormat::Wav))]
            );
            assert_eq!(conversions, [(ResamplerKind::Rubato, 44_100, rate, false)]);
            let stages: Vec<_> = std::iter::from_fn(|| playback.try_recv().ok())
                .filter_map(|envelope| match envelope.event {
                    AudioEvent::PlaybackResamplerConfigured {
                        source_sample_rate,
                        host_sample_rate,
                        active,
                        ..
                    } => Some((source_sample_rate, host_sample_rate, active)),
                    _ => None,
                })
                .collect();
            assert_eq!(stages, [(44_100, rate, true)]);
        }
    }

    #[kithara::test(native, tokio)]
    async fn prepares_source_registration_without_worker_activity() {
        let pools = pools();
        let path = assets::audio_wav_frames_44100()
            .path()
            .expect("native WAV fixture");
        let stream = FileConfig::for_src(FileSrc::Local(path.to_owned()))
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build();
        let config = AudioConfig::<File<TestPools>, NoResamplerBackend>::for_stream(stream).build();
        let mut audio = Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
            .await
            .expect("prepare decoded source without a decoder worker");
        let activity = audio.activity();
        let mut writer = audio
            .take_activity_writer()
            .expect("source hands off its sole writer");
        writer.set_playing(true);
        assert!(activity.is_playing());
        assert!(audio.take_activity_writer().is_none());
    }
}
