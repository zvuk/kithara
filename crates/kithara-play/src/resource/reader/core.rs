use std::{
    fmt::{self, Debug, Formatter},
    num::{NonZeroU32, NonZeroUsize},
    pin::pin,
};

use delegate::delegate;
use futures::future::{Either, select};
use kithara_audio::{
    Audio, AudioObserver, AudioReadError, AudioReader, ChunkOutcome, ReadOutcome, ResamplerBackend,
    SeekOutcome,
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_command::{Inbox, Sender};
use kithara_config::bon::Builder;
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::{EventBus, EventReceiver, EventSet};
use kithara_hls::Hls;
use kithara_platform::{
    CancelToken, CancelWakerGuard, maybe_send::BoxFuture, sync::Arc, time::Duration,
    tokio::sync::watch,
};
use kithara_render::{
    LaneProtocol, LaneStart, LoadRefusal, Open, OpenedPcm, PcmReceiver, StreamWake, TrackConfig,
};
use kithara_signal::{AudioSpec, FrameCount};
use tracing::warn;

use super::super::{
    ResourceConfig, ResourceLane,
    source::{ResolvedSource, SourceProtocol, resolve_source},
};
use crate::{PlayError, PlayWorker};

/// Failure opening a directly owned resource and preparing its first input.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ResourceOpenError {
    /// The cancel token was already cancelled before open started.
    #[error("resource open cancelled")]
    Cancelled,
    /// Source detection, configuration, or decoder initialization failed.
    #[error("resource open failed: {0}")]
    Open(#[from] DecodeError),
    /// The opened reader could not prepare its first input.
    #[error("preload failed: {0}")]
    Preload(#[from] AudioReadError),
}

/// Playlist or container metadata resolved before playback starts.
#[derive(Debug, Clone, PartialEq, Builder)]
#[builder(crate = ::kithara_config::bon)]
#[non_exhaustive]
pub struct ResourceMetadata {
    #[builder(default)]
    pub metadata: TrackMetadata,
    pub duration: Option<Duration>,
    pub has_protected_content: bool,
    /// Explicit source liveness, independent of an unknown duration.
    pub is_live: bool,
}

struct ProbeWake;

impl kithara_stream::WorkerWake for ProbeWake {
    fn defer(&self) {}

    fn wake(&self) {}
}

/// A directly owned decoded reader used outside the deck's packet-ring path.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Resource {
    #[field(get, deref = false)]
    src: Arc<str>,
    #[field(get = event_bus)]
    bus: EventBus,
    reader: Box<dyn AudioReader>,
}

impl Resource {
    /// Wraps a directly owned reader and prepares its first input off-RT.
    #[must_use]
    pub fn from_reader<R: AudioReader + 'static>(mut reader: R, src: Option<Arc<str>>) -> Self {
        let bus = reader.event_bus().clone();
        let src = src.unwrap_or_else(|| Arc::from("unknown"));
        if let Err(error) = reader.preload() {
            warn!(%src, %error, "resource preload failed");
        }
        Self {
            src,
            bus,
            reader: Box::new(reader),
        }
    }

    /// Opens a decoded source for direct pulls by the dispatcher owning `wake`.
    ///
    /// # Errors
    /// Returns source detection, configuration, or decoder initialization failures.
    pub async fn open<S, B>(
        mut config: ResourceConfig<S, B>,
        wake: kithara_worker::Wake,
        pools: PoolRegion<S>,
    ) -> Result<Self, DecodeError>
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        let src: Arc<str> = Arc::from(config.src.to_string());
        let source_type = resolve_source(&mut config).await?;
        let wake: Arc<dyn kithara_stream::WorkerWake> = Arc::new(StreamWake::new(wake));
        Ok(match source_type {
            ResolvedSource::File {
                src: source,
                response,
            } => {
                config.src = source;
                Self::from_reader(
                    Audio::prepare(config.build_file_config(None, response), wake, pools).await?,
                    Some(src),
                )
            }
            ResolvedSource::Hls { url, playlist } => {
                config.src = super::super::ResourceSrc::Url(url);
                Self::from_reader(
                    Audio::prepare(
                        config.build_hls_config(pools.clone(), None, playlist)?,
                        wake,
                        pools,
                    )
                    .await?,
                    Some(src),
                )
            }
        })
    }

    /// Opens a decoded source and prepares its first input under `cancel`.
    ///
    /// # Errors
    /// Returns [`ResourceOpenError::Cancelled`] when `cancel` is already
    /// cancelled, open failures as [`ResourceOpenError::Open`], and preload
    /// failures as [`ResourceOpenError::Preload`].
    pub async fn open_preloaded<S, B>(
        mut config: ResourceConfig<S, B>,
        cancel: &CancelToken,
        wake: kithara_worker::Wake,
        pools: PoolRegion<S>,
    ) -> Result<Self, ResourceOpenError>
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        if cancel.is_cancelled() {
            return Err(ResourceOpenError::Cancelled);
        }
        config.set_cancel(cancel.child());
        let mut resource = Self::open(config, wake, pools).await?;
        resource.preload().await?;
        Ok(resource)
    }

    /// Prepares input on the reader's owning thread without a producer gate.
    ///
    /// # Errors
    /// Returns the reader's source or decoder failure.
    pub async fn preload(&mut self) -> Result<(), AudioReadError> {
        self.reader.preload()
    }

    /// Resolves duration and encryption metadata without attaching a lane or
    /// starting playback.
    ///
    /// # Errors
    /// Returns source detection, configuration, playlist, or decoder setup failures.
    pub async fn probe_metadata<S, B>(
        mut config: ResourceConfig<S, B>,
        pools: PoolRegion<S>,
    ) -> Result<ResourceMetadata, DecodeError>
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        match resolve_source(&mut config).await? {
            ResolvedSource::Hls { url, playlist } => {
                config.src = super::super::ResourceSrc::Url(url);
                let hls_config = config.build_hls_stream_config(pools, playlist)?;
                let metadata =
                    Hls::probe_metadata(hls_config)
                        .await
                        .map_err(|error| DecodeError::Io {
                            source: std::io::Error::other(error),
                        })?;
                Ok(ResourceMetadata {
                    metadata: TrackMetadata::default(),
                    duration: metadata.duration,
                    has_protected_content: metadata.has_protected_content,
                    is_live: metadata.is_live,
                })
            }
            ResolvedSource::File { src, response } => {
                config.src = src;
                let audio = Audio::prepare(
                    config.build_file_config(None, response),
                    Arc::new(ProbeWake),
                    pools,
                )
                .await?;
                Ok(ResourceMetadata {
                    metadata: audio.metadata().clone(),
                    duration: audio.duration(),
                    has_protected_content: false,
                    is_live: false,
                })
            }
        }
    }

    /// Subscribe to unified source and decoder events.
    #[must_use]
    pub fn subscribe<E: EventSet>(&self) -> EventReceiver<E> {
        self.bus.subscribe()
    }

    delegate! {
        to self.reader {
            /// Adaptive bitrate control, when the source has one.
            #[must_use]
            pub fn abr_handle(&self) -> Option<kithara_abr::AbrHandle>;
            /// Source span already cached on disk.
            #[must_use]
            pub fn cached_span(&self) -> Duration;
            /// Source position through which input has been decoded.
            #[must_use]
            pub fn decoded_frontier(&self) -> Duration;
            /// Total source duration, when known.
            #[must_use]
            pub fn duration(&self) -> Option<Duration>;
            /// Tags captured from the source.
            #[must_use]
            pub fn metadata(&self) -> &TrackMetadata;
            /// Current committed source position.
            #[must_use]
            pub fn position(&self) -> Duration;
            /// Current decoded-audio format.
            #[must_use]
            pub fn spec(&self) -> AudioSpec;
            /// Read one decoded chunk with its metadata.
            pub fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError>;
            /// Read interleaved decoded samples.
            pub fn read(&mut self, buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError>;
            /// Read deinterleaved decoded samples.
            pub fn read_planar<'a>(
                &mut self,
                output: &'a mut [&'a mut [f32]],
            ) -> Result<ReadOutcome, AudioReadError>;
            /// Seek synchronously on the source's owning thread.
            pub fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError>;
            /// Rebuild decoder resampling on the source's owning thread.
            pub fn set_host_sample_rate(&mut self, sample_rate: NonZeroU32);
        }
    }
}

impl Debug for Resource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Resource")
            .field("src", &self.src)
            .finish_non_exhaustive()
    }
}

type ResourceOpen = Result<(OpenedTrack, ResourceLane, FrameCount), LoadRefusal>;
type LaneChannel = (Sender<LaneProtocol>, Inbox<LaneProtocol>);
type ResourceOpener =
    dyn FnOnce(Duration, LaneStart, Inbox<LaneProtocol>) -> BoxFuture<'static, ResourceOpen> + Send;

pub(super) fn geometry(
    warp: &kithara_warp::WarpConfig,
    audio_buffer_chunks: NonZeroUsize,
) -> Result<FrameCount, PlayError> {
    let packet = kithara_render::pcm_quantum(warp).get();
    audio_buffer_chunks
        .get()
        .checked_add(1)
        .and_then(|packets| packets.checked_mul(packet))
        .and_then(|frames| frames.checked_sub(1))
        .map(FrameCount::new)
        .ok_or_else(|| PlayError::Internal("lane ring frame depth overflow".into()))
}

/// The lane sizes a source's configuration fixes before it opens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LaneGeometry {
    /// Maximum rendered lead, including the held packet.
    pub(crate) ring_depth: FrameCount,
    /// Length of the lane's Jump ramp.
    pub(crate) declick: FrameCount,
}

/// A single-use source open and its preparation-owned lane wiring.
pub struct ResourceLoad {
    pub(super) opener: Box<ResourceOpener>,
    pub(super) channel: Box<dyn Fn() -> LaneChannel + Send>,
    pub(super) protocol: watch::Receiver<Option<SourceProtocol>>,
    pub(super) cancel: Option<CancelToken>,
    pub(super) geometry: Result<LaneGeometry, PlayError>,
}

impl Debug for ResourceLoad {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResourceLoad")
            .finish_non_exhaustive()
    }
}

impl ResourceLoad {
    fn config_geometry(
        track: &TrackConfig,
        rate: Option<NonZeroU32>,
    ) -> Result<LaneGeometry, PlayError> {
        let ring_depth = geometry(track.warp(), track.audio_buffer_chunks())?;
        let rate = rate.ok_or_else(|| {
            PlayError::Internal("lane geometry requires the prepared host sample rate".into())
        })?;
        Ok(LaneGeometry {
            ring_depth,
            declick: track.declick_frames(rate),
        })
    }

    /// Allocates the owner's lane sender before transferring the inbox in Load.
    pub(crate) fn lane_channel(&self) -> LaneChannel {
        (self.channel)()
    }

    /// Watch channel reporting the load's resolved transport protocol.
    #[must_use]
    pub fn protocol(&self) -> watch::Receiver<Option<SourceProtocol>> {
        self.protocol.clone()
    }

    pub(crate) fn lane_geometry(&self) -> Result<LaneGeometry, PlayError> {
        self.geometry.clone()
    }

    /// Captures source inputs, the playback worker and decoder observer for one open.
    #[must_use]
    pub(in crate::resource) fn prepared<S, B>(
        config: ResourceConfig<S, B>,
        track: TrackConfig,
        worker: PlayWorker<S>,
        observer: Box<dyn AudioObserver>,
        cancel_link: Option<CancelWakerGuard>,
    ) -> Self
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        let geometry = Self::config_geometry(&track, config.host_sample_rate);
        let channel_worker = worker.clone();
        let cancel = config.cancel.clone();
        let (protocol_tx, protocol) = watch::channel(SourceProtocol::initial(&config.src));
        Self {
            opener: Box::new(move |position, start, inbox| {
                Box::pin(async move {
                    let src: Arc<str> = Arc::from(config.src.to_string());
                    let mut config = config;
                    let source_type = resolve_source(&mut config).await?;
                    let resolved_protocol = match &source_type {
                        ResolvedSource::File { .. } => SourceProtocol::File,
                        ResolvedSource::Hls { .. } => SourceProtocol::Hls,
                    };
                    let _ = protocol_tx.send(Some(resolved_protocol));
                    let cancel = config.cancel.clone();
                    let (opened, lane, latency) = match source_type {
                        ResolvedSource::File { src, response } => {
                            config.src = src;
                            let audio = config.build_file_config(Some(observer), response);
                            let (opened, lane, latency) =
                                worker.load(audio, track, position, start, inbox).await?;
                            (
                                opened,
                                ResourceLane::new(lane, cancel, cancel_link),
                                latency,
                            )
                        }
                        ResolvedSource::Hls { url, playlist } => {
                            config.src = super::super::ResourceSrc::Url(url);
                            let audio = config.build_hls_config(
                                worker.pools().clone(),
                                Some(observer),
                                playlist,
                            )?;
                            let (opened, lane, latency) =
                                worker.load(audio, track, position, start, inbox).await?;
                            (
                                opened,
                                ResourceLane::new(lane, cancel, cancel_link),
                                latency,
                            )
                        }
                    };
                    Ok((OpenedTrack::new(opened, src), lane, latency))
                })
            }),
            channel: Box::new(move || channel_worker.lane_channel()),
            protocol,
            cancel,
            geometry,
        }
    }
}

/// The owner-facing receiver and source facts returned by a dispatcher load.
pub struct OpenedTrack {
    pub pcm: Box<PcmReceiver>,
    pub src: Arc<str>,
    pub playhead: Arc<dyn kithara_stream::PlayheadRead>,
    pub abr: Option<kithara_abr::AbrHandle>,
    /// Prepared out of line to keep dispatcher receipts compact.
    pub metadata: Box<TrackMetadata>,
}

impl Debug for OpenedTrack {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenedTrack")
            .field("src", &self.src)
            .finish_non_exhaustive()
    }
}

impl OpenedTrack {
    pub(super) fn new(opened: OpenedPcm, src: Arc<str>) -> Self {
        Self {
            pcm: Box::new(opened.receiver),
            src,
            playhead: opened.playhead,
            abr: opened.abr,
            metadata: Box::new(opened.metadata),
        }
    }
}

impl Open for ResourceLoad {
    type Lane = ResourceLane;
    type Opened = OpenedTrack;

    /// Opens once with cancellation and concrete pool ownership captured at construction.
    async fn open(
        self,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> Result<(OpenedTrack, ResourceLane, FrameCount), LoadRefusal> {
        let open = (self.opener)(position, start, inbox);
        match self.cancel {
            None => open.await,
            Some(cancel) => match select(pin!(cancel.cancelled()), pin!(open)).await {
                Either::Left(((), _open)) => Err(LoadRefusal::Cancelled),
                Either::Right((opened, _cancel)) => opened,
            },
        }
    }
}

/// Transfer the directly owned reader to another off-RT consumer.
impl From<Resource> for Box<dyn AudioReader> {
    fn from(resource: Resource) -> Self {
        resource.reader
    }
}

#[cfg(test)]
mod tests {
    use kithara_warp::WarpCapabilities;

    /// Whether an available Warp rendering backend changes playback rate.
    #[must_use]
    const fn supports_playback_rate() -> bool {
        let backends = StretchKind::all();
        let mut index = 0;
        while index < backends.len() {
            if backends[index]
                .capabilities()
                .contains(WarpCapabilities::RATE)
            {
                return true;
            }
            index += 1;
        }
        false
    }

    use std::{
        num::{NonZeroU32, NonZeroUsize},
        sync::atomic::{AtomicU8, Ordering},
    };

    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_audio::{
        AudioControl, AudioObserverSlot, AudioRead, AudioSession, ReadOutcome, SeekOutcome,
    };
    use kithara_command::{Batch, Outcome, Seq, When};
    use kithara_decode::TrackMetadata;
    use kithara_platform::{CancelToken, sync::Arc};
    use kithara_render::{
        LaneCommand, LaneTask,
        bridge::{DeckPart, Fade, Slot, SlotState},
        rt::{DeckMixerConfig, StreamShape},
    };
    use kithara_signal::{AudioSpec, SegmentId, SessionFrame};
    use kithara_sync::SpeedCurve;
    use kithara_test_fixtures::assets;
    use kithara_test_utils::{TestTempDir, kithara};
    use kithara_warp::{StretchKind, WarpConfig};
    use num_traits::ToPrimitive;

    use super::*;
    use crate::{
        PlayWorker, PlayWorkerConfig, ResourceSrc, consts,
        test_pools::{TestPools, pools},
    };

    #[kithara::test]
    fn opened_source_facts_can_be_released_while_pcm_remains_live() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("source rate"));
        let mut ring = kithara_render::mock::PacketRing::new(spec, Duration::from_secs(1), 2);
        let artwork = Arc::new(vec![1, 2, 3]);
        let released = Arc::downgrade(&artwork);
        let metadata = TrackMetadata {
            album: Some("album".into()),
            artist: Some("artist".into()),
            title: Some("title".into()),
            artwork: Some(artwork),
            ..TrackMetadata::default()
        };
        let opened = OpenedTrack::new(
            OpenedPcm {
                receiver: ring.receiver.take().expect("PCM receiver"),
                playhead: ring.playhead(),
                metadata,
                abr: None,
            },
            Arc::from("source"),
        );
        assert_eq!(opened.metadata.album.as_deref(), Some("album"));
        assert_eq!(opened.metadata.artist.as_deref(), Some("artist"));
        assert_eq!(opened.metadata.title.as_deref(), Some("title"));
        assert_eq!(
            opened.metadata.artwork.as_deref().map(Vec::as_slice),
            Some([1, 2, 3].as_slice())
        );
        assert!(opened.abr.is_none());

        drop(opened.metadata);

        assert!(released.upgrade().is_none());
        assert_eq!(opened.pcm.spec(), spec);
        assert_eq!(opened.src.as_ref(), "source");
    }

    #[kithara::test]
    fn pcm_payload_does_not_retain_its_opening_source_label() {
        let spec = AudioSpec::stereo(NonZeroU32::new(44_100).expect("source rate"));
        let mut packets = kithara_render::mock::PacketRing::new(spec, Duration::from_secs(1), 2);
        packets.push(kithara_render::PcmPacket::Chunk(Box::new(
            kithara_render::mock::chunk(spec, SegmentId::FIRST, 0, 0, &[0.25; 16]),
        )));
        let src: Arc<str> = Arc::from("opening-source");
        let released = Arc::downgrade(&src);
        let pcm = OpenedTrack::new(
            OpenedPcm {
                receiver: packets.receiver.take().expect("PCM receiver"),
                metadata: TrackMetadata::default(),
                abr: None,
                playhead: packets.playhead(),
            },
            src,
        )
        .pcm;
        assert!(
            released.upgrade().is_none(),
            "PCM must not retain off-RT source metadata"
        );
        assert_eq!(pcm.spec(), spec);
        assert_eq!(pcm.next_chunk_info().expect("admitted packet").frames, 8);
    }

    #[kithara::test]
    fn a_load_requires_its_worker_separately_from_source_inputs() {
        let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
            ResourceSrc::parse("https://example.com/song.mp3").expect("source"),
        )
        .store(AssetStore::builder(pools()).build())
        .host_sample_rate(crate::mock::SAMPLE_RATE)
        .build();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let load = crate::ResourcePrep::builder()
            .worker(worker)
            .build()
            .prepare(
                config,
                &crate::mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("prepared source load")
            .1;
        let (_sender, _inbox) = load.lane_channel();
        assert!(load.lane_geometry().is_ok());
    }

    #[kithara::test(tokio)]
    #[kithara::hang_watchdog(ctx = String)]
    async fn a_direct_resource_decodes_to_the_end_without_a_play_worker() {
        let dir = TestTempDir::new();
        let path = dir.path().join("direct.wav");
        std::fs::write(&path, assets::fixed_constant_wav_cd_half_4096().bytes())
            .expect("float WAV");
        let config: ResourceConfig<TestPools> =
            ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path))
                .store(
                    AssetStore::builder(pools())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build();
        let wake = kithara_worker::Wake::default();
        let resource = {
            // WHY: The fixture's disk open must consume real time before the watchdog expires.
            let _real_io = kithara_platform::flash::real_io();
            hang_tick!("direct resource awaits its source open".to_owned());
            kithara_platform::time::timeout(
                __hang_detector.remaining(),
                Resource::open(config, wake.clone(), pools()),
            )
            .await
            .expect("direct reader opens within the watchdog budget")
            .expect("direct reader")
        };
        hang_reset!();
        let mut reader: Box<dyn AudioReader> = resource.into();
        assert_eq!(reader.spec().sample_rate, crate::mock::SAMPLE_RATE);
        let mut frames = 0;
        loop {
            hang_tick!(format!("direct reader waits for EOF after {frames} frames"));
            match reader.next_chunk().expect("decoded chunk") {
                ChunkOutcome::Chunk(chunk) => {
                    frames += chunk.frames();
                    hang_reset!();
                }
                ChunkOutcome::Pending { .. } => {
                    // WHY: the source reads on real threads and wakes the
                    // reader's owner once the bytes it waits for land.
                    let _real_io = kithara_platform::flash::real_io();
                    let wake = wake.clone();
                    let budget = __hang_detector.remaining();
                    let _ = kithara_platform::tokio::task::spawn_blocking(move || {
                        kithara_worker::mock::wait_wake(&wake, budget)
                    })
                    .await;
                }
                ChunkOutcome::Eof { .. } => {
                    assert_eq!(frames, 4096);
                    return;
                }
            }
        }
    }

    #[kithara::test]
    #[case::configured(Some(64), 255)]
    #[case::uncapped(None, 1_023)]
    #[case::source_bound(Some(512), 1_023)]
    fn lane_geometry_bounds_the_held_packet_and_ring(
        #[case] quantum: Option<usize>,
        #[case] expected_frames: usize,
    ) {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
            ResourceSrc::parse("https://example.com/song.wav").expect("valid source"),
        )
        .store(AssetStore::builder(pools()).build())
        .host_sample_rate(NonZeroU32::new(48_000).expect("nonzero rate"))
        .audio_buffer_chunks(NonZeroUsize::new(3).expect("nonzero ring"))
        .build();
        let load = crate::ResourcePrep::builder()
            .worker(worker)
            .warp(
                WarpConfig::builder()
                    .source_block_frames(NonZeroUsize::new(256).expect("nonzero block"))
                    .maybe_render_quantum_frames(quantum.and_then(NonZeroUsize::new))
                    .build(),
            )
            .build()
            .prepare(
                config,
                &crate::SessionOutputView::new(NonZeroU32::new(48_000).expect("nonzero rate"))
                    .get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("prepared source load")
            .1;

        let ring_depth = load
            .lane_geometry()
            .expect("bounded lane geometry")
            .ring_depth;

        assert_eq!(ring_depth, FrameCount::new(expected_frames));
    }

    #[kithara::test]
    #[case::packet_count(usize::MAX, 1)]
    #[case::frame_count(1, usize::MAX)]
    fn lane_geometry_refuses_overflow(#[case] chunks: usize, #[case] packet: usize) {
        let warp = WarpConfig::builder()
            .source_block_frames(NonZeroUsize::new(packet).expect("nonzero packet"))
            .build();

        assert!(matches!(
            geometry(&warp, NonZeroUsize::new(chunks).expect("nonzero ring")),
            Err(PlayError::Internal(detail)) if detail == "lane ring frame depth overflow"
        ));
    }

    #[kithara::test(tokio)]
    #[case::queue(true)]
    #[case::track(false)]
    #[kithara::hang_watchdog(ctx = String)]
    async fn cancellation_precedes_in_flight_future_drop(#[case] cancel_queue: bool) {
        use futures::{channel::oneshot, future};

        struct Probe {
            cancel: CancelToken,
            state: Arc<AtomicU8>,
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                self.state.store(
                    if self.cancel.is_cancelled() { 1 } else { 2 },
                    Ordering::SeqCst,
                );
            }
        }

        let owner = CancelToken::root();
        let queue_cancel = owner.child();
        let track_cancel = owner.child();
        let prep = crate::ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .cancel(queue_cancel.clone())
            .build();
        let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
            ResourceSrc::parse("https://example.com/song.mp3").expect("valid original source"),
        )
        .store(AssetStore::builder(pools()).build())
        .cancel(track_cancel.clone())
        .build();
        let (prepared, mut load) = prep
            .prepare(
                config,
                &crate::mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("unmeasured preparation");
        let cancel = prepared.cancel.clone().expect("per-track child");
        let source = load.opener;
        let state = Arc::new(AtomicU8::new(0));
        let probe = Probe {
            cancel,
            state: Arc::clone(&state),
        };
        let (started_tx, started_rx) = oneshot::channel();
        load.opener = Box::new(move |_, _, _| {
            Box::pin(async move {
                let _source = source;
                let _probe = probe;
                started_tx.send(()).expect("canceller waits for the future");
                future::pending::<()>().await;
                Err(LoadRefusal::Cancelled)
            })
        });
        let (_sender, inbox) = load.lane_channel();
        let opening = load.open(
            Duration::ZERO,
            crate::TrackSettings::default().lane_start(),
            inbox,
        );
        let canceller = async {
            started_rx.await.expect("the open started");
            if cancel_queue {
                queue_cancel.cancel();
            } else {
                track_cancel.cancel();
            }
        };
        hang_tick!("waiting for the cancelled open to release its future".to_owned());
        let (opened, ()) = kithara_platform::time::timeout(
            __hang_detector.remaining(),
            future::join(opening, canceller),
        )
        .await
        .expect("the cancelled open releases its future within the watchdog budget");
        hang_reset!();

        assert!(matches!(opened, Err(LoadRefusal::Cancelled)));
        assert_eq!(state.load(Ordering::SeqCst), 1);
    }

    struct DropProbe {
        state: Arc<AtomicU8>,
        cancel: CancelToken,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let state = if self.cancel.is_cancelled() {
                consts::DROPPED_AFTER_CANCEL
            } else {
                consts::DROPPED_BEFORE_CANCEL
            };
            self.state.store(state, Ordering::SeqCst);
        }
    }

    struct EofReader {
        spec: AudioSpec,
        bus: EventBus,
        _drop_probe: Option<DropProbe>,
        meta: TrackMetadata,
        samples: Vec<f32>,
        position_frames: usize,
        total_frames: usize,
    }

    impl Default for EofReader {
        fn default() -> Self {
            Self {
                bus: EventBus::default(),
                meta: TrackMetadata::default(),
                spec: AudioSpec::stereo(NonZeroU32::new(consts::SAMPLE_RATE).expect("static rate")),
                position_frames: 0,
                total_frames: 0,
                samples: Vec::new(),
                _drop_probe: None,
            }
        }
    }

    impl EofReader {
        fn eof(&self) -> ReadOutcome {
            ReadOutcome::Eof {
                position: self.position_duration(),
            }
        }

        fn position_duration(&self) -> Duration {
            let frames = u32::try_from(self.position_frames).expect("test frame count fits u32");
            Duration::from_secs_f64(f64::from(frames) / f64::from(consts::SAMPLE_RATE))
        }

        fn take_frames(&mut self, capacity: usize) -> Option<NonZeroUsize> {
            let frames = capacity.min(self.total_frames - self.position_frames);
            self.position_frames += frames;
            NonZeroUsize::new(frames)
        }

        fn with_drop_probe(cancel: CancelToken, state: Arc<AtomicU8>) -> Self {
            Self {
                _drop_probe: Some(DropProbe { state, cancel }),
                ..Self::default()
            }
        }
    }

    impl AudioSession for EofReader {
        fn duration(&self) -> Option<Duration> {
            let frames = u32::try_from(self.total_frames).expect("test frame count fits u32");
            Some(Duration::from_secs_f64(
                f64::from(frames) / f64::from(consts::SAMPLE_RATE),
            ))
        }

        fn event_bus(&self) -> &EventBus {
            &self.bus
        }

        fn metadata(&self) -> &TrackMetadata {
            &self.meta
        }
    }

    impl AudioRead for EofReader {
        fn position(&self) -> Duration {
            self.position_duration()
        }

        fn read(&mut self, buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
            let Some(frames) = self.take_frames(buf.len() / 2) else {
                return Ok(self.eof());
            };
            let samples = frames.get() * 2;
            let end = self.position_frames * 2;
            buf[..samples].copy_from_slice(&self.samples[end - samples..end]);
            Ok(ReadOutcome::Frames {
                count: NonZeroUsize::new(samples).expect("non-zero stereo sample count"),
                position: self.position_duration(),
                source_span: None,
            })
        }

        fn read_planar<'a>(
            &mut self,
            output: &'a mut [&'a mut [f32]],
        ) -> Result<ReadOutcome, AudioReadError> {
            let capacity = output.first().map_or(0, |channel| channel.len());
            let Some(frames) = self.take_frames(capacity) else {
                return Ok(self.eof());
            };
            let start = self.position_frames - frames.get();
            for (index, channel) in output.iter_mut().enumerate() {
                for (offset, sample) in channel[..frames.get()].iter_mut().enumerate() {
                    *sample = self.samples[(start + offset) * 2 + index];
                }
            }
            Ok(ReadOutcome::Frames {
                count: frames,
                position: self.position_duration(),
                source_span: None,
            })
        }

        fn spec(&self) -> AudioSpec {
            self.spec
        }
    }

    impl AudioControl for EofReader {
        fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
            Ok(SeekOutcome::Landed {
                target: position,
                landed_at: position,
            })
        }
    }

    impl kithara_worker::Task for EofReader {
        fn tick(&mut self) -> kithara_worker::TickResult {
            kithara_worker::TickResult::Waiting
        }
    }

    impl LaneTask for EofReader {
        fn poll_commands(&mut self, _context: &mut std::task::Context<'_>) -> std::task::Poll<()> {
            std::task::Poll::Pending
        }

        fn preload_status(&mut self) -> Result<bool, LoadRefusal> {
            Ok(true)
        }

        fn set_priority(&mut self, _class: kithara_render::ServiceClass) {}
    }

    use crate::consts::{FILL_TICKS, RATE_RING_PACKETS};

    /// Drives the lane to output backpressure while native preparation completes.
    #[kithara::hang_watchdog]
    async fn fill(lane: &mut impl LaneTask) {
        let _real_io = kithara_platform::flash::real_io();
        let mut progress = 0;
        loop {
            hang_tick!();
            let result = {
                let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                let _ = lane.poll_commands(&mut context);
                lane.recycle();
                lane.tick()
            };
            lane.preload_status().expect("lane remains available");
            match result {
                kithara_worker::TickResult::Progress => {
                    progress += 1;
                    assert!(
                        progress < FILL_TICKS,
                        "the lane did not stop making progress within {FILL_TICKS} ticks"
                    );
                    hang_reset!();
                }
                kithara_worker::TickResult::Backpressured | kithara_worker::TickResult::Done => {
                    return;
                }
                _ => kithara_platform::tokio::task::yield_now().await,
            }
        }
    }

    #[kithara::hang_watchdog(ctx = String)]
    async fn warped_player_resource(
        speed: f32,
        src: &str,
        dir: TestTempDir,
    ) -> (OpenedTrack, ResourceLane, Sender<LaneProtocol>, TestTempDir) {
        let path = dir.path().join(format!("{src}.wav"));
        let sample_rate = NonZeroU32::new(consts::SAMPLE_RATE).expect("static rate");
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let warp = WarpConfig::builder().speed(speed).build();
        let load: ResourceLoad = crate::ResourcePrep::builder()
            .worker(worker)
            .warp(warp)
            .build()
            .prepare(
                ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path))
                    .store(AssetStore::builder(pools()).build())
                    .host_sample_rate(sample_rate)
                    .audio_buffer_chunks(
                        NonZeroUsize::new(RATE_RING_PACKETS).expect("nonzero ring"),
                    )
                    .build(),
                &crate::SessionOutputView::new(sample_rate).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("prepared source load")
            .1;
        let (sender, inbox) = load.lane_channel();
        let start = crate::TrackSettings::builder()
            .speed(speed)
            .build()
            .lane_start();
        let (opened, lane, _) = {
            // WHY: The decoder reads the fixture on a real thread outside Flash's task count.
            let _real_io = kithara_platform::flash::real_io();
            hang_tick!(format!("warped fixture {src} awaits its source"));
            let (opened, lane, _latency) = kithara_platform::time::timeout(
                __hang_detector.remaining(),
                load.open(Duration::ZERO, start, inbox),
            )
            .await
            .expect("fixture source makes progress")
            .expect("URI opens");
            (opened, lane, _latency)
        };
        hang_reset!();
        (opened, lane, sender, dir)
    }

    /// Host blocks a speed change may wait behind a full lane ring before it sounds.
    fn rate_change_window() -> usize {
        let ring_lead = geometry(
            &WarpConfig::builder().build(),
            NonZeroUsize::new(RATE_RING_PACKETS).expect("nonzero ring"),
        )
        .expect("bounded lane geometry");
        ring_lead.get() / consts::BLOCK_FRAMES + 2
    }

    async fn rate_change_blocks(
        mixer: &mut crate::mock::MixerRig,
        lane: &mut ResourceLane,
        control: &mut Sender<LaneProtocol>,
        seq: Seq,
        built_frames: i64,
        applied_frames: i64,
    ) -> (SessionFrame, Vec<Seq>) {
        let block_frames =
            i64::try_from(consts::BLOCK_FRAMES).expect("block frames fit the session");
        let mut at = SessionFrame::new(block_frames);
        let mut applied_at = None;
        let mut receipts = Vec::new();
        let blocks = rate_change_window();
        let mut pcm = [[0.0; consts::BLOCK_FRAMES]; 2];
        for _ in 0..blocks {
            let before = mixer.ends.snapshot.read().slots[0].position;
            fill(lane).await;
            let [left, right] = &mut pcm;
            mixer
                .block(at, [left, right])
                .expect("rate-change host block");
            for receipt in control.receipts() {
                if let Outcome::Applied { at: lane_at, .. } = receipt.outcome() {
                    receipts.push(receipt.seq());
                    if receipt.seq() == seq {
                        applied_at = Some(*lane_at);
                    }
                }
            }
            let snapshot = mixer.ends.snapshot.read();
            let advance = snapshot.slots[0].position - before;
            let source_frames = (advance * f64::from(consts::SAMPLE_RATE))
                .round()
                .to_i64()
                .expect("fixture source advance fits i64");
            if !supports_playback_rate() {
                assert_eq!(
                    source_frames, block_frames,
                    "a fixed lane advances at unity speed"
                );
                return (at, receipts);
            }
            if let Some(lane_at) = applied_at {
                let mark = snapshot.slots[0]
                    .mark
                    .expect("a playing slot publishes its mark");
                assert_eq!(lane_at.segment, mark.lane.segment);
                let session_at = SessionFrame::new(
                    i64::from(mark.session)
                        + i64::try_from(lane_at.frame)
                            .expect("applied lane frame fits the session")
                        - i64::try_from(mark.lane.frame)
                            .expect("marked lane frame fits the session"),
                );
                if at + FrameCount::new(consts::BLOCK_FRAMES) <= session_at {
                    assert_eq!(
                        source_frames, built_frames,
                        "the lane lead keeps its built speed"
                    );
                }
                if at >= session_at {
                    assert_eq!(
                        source_frames, applied_frames,
                        "the observed speed matches the processor rate"
                    );
                    return (at, receipts);
                }
            } else {
                assert_eq!(
                    source_frames, built_frames,
                    "the lane has not applied its speed change"
                );
            }
            at = at + FrameCount::new(consts::BLOCK_FRAMES);
        }
        panic!("the SetSpeed frame was not reached within {blocks} host blocks");
    }

    #[kithara::test(native, tokio)]
    async fn playback_rate_reports_only_a_real_warp_control() {
        // Stereo, long enough to sound through the whole window at the fastest speed, 1.5.
        let samples = vec![0.5; (rate_change_window() + 1) * consts::BLOCK_FRAMES * 3 / 2 * 2];
        let mut fixed = Resource::from_reader(
            EofReader {
                samples: samples.clone(),
                total_frames: samples.len() / 2,
                ..EofReader::default()
            },
            None,
        );
        let mut buffer = vec![0.0; consts::BLOCK_FRAMES * 2];
        assert!(
            matches!(fixed.read(&mut buffer).expect("direct reader block"),
            ReadOutcome::Frames { count, .. } if count.get() == consts::BLOCK_FRAMES * 2)
        );
        let block_frames = u32::try_from(consts::BLOCK_FRAMES).expect("block size fits u32");
        let seconds = f64::from(block_frames) / f64::from(consts::SAMPLE_RATE);
        assert_eq!(fixed.position(), Duration::from_secs_f64(seconds));

        let pools = pools();
        let shape = StreamShape::new(
            NonZeroU32::new(u32::try_from(consts::BLOCK_FRAMES).expect("block size fits u32"))
                .expect("nonzero block"),
            NonZeroU32::new(consts::SAMPLE_RATE).expect("sample rate"),
        );
        let mut mixer = crate::mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools)
            .expect("offline mixer");
        let directory = TestTempDir::new();
        crate::mock::write_pcm_wav(
            &directory.path().join("rate.wav"),
            &samples,
            AudioSpec::stereo(NonZeroU32::new(consts::SAMPLE_RATE).expect("static rate")),
        )
        .expect("engine-sized float WAV");
        let (opened, mut lane, mut control, _dir) =
            warped_player_resource(1.25, "rate", directory).await;
        assert_eq!(
            block_frames % 4,
            0,
            "chosen speeds advance whole source frames"
        );
        let (built_frames, applied_frames) = if supports_playback_rate() {
            (
                i64::from(block_frames) * 5 / 4,
                i64::from(block_frames) * 3 / 2,
            )
        } else {
            (i64::from(block_frames), i64::from(block_frames))
        };
        let slot = Slot::new(0);
        mixer
            .send(
                When::Next,
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot,
                    pcm: opened.pcm,
                    segment: SegmentId::FIRST,
                },
            )
            .expect("attach warped lane");
        mixer
            .send(
                When::Next,
                DeckPart::Start {
                    slot,
                    fade: Fade::Declick,
                },
            )
            .expect("start warped lane");
        fill(&mut lane).await;
        let mut pcm = [[0.0; consts::BLOCK_FRAMES]; 2];
        let [left, right] = &mut pcm;
        mixer
            .block(SessionFrame::new(0), [left, right])
            .expect("built-speed block");
        let before = mixer.ends.snapshot.read().slots[0].position;
        assert_eq!(
            (before * f64::from(consts::SAMPLE_RATE))
                .round()
                .to_i64()
                .expect("fixture source position fits i64"),
            built_frames
        );
        let seq = control
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(1.5))],
                },
            )
            .expect("rate command");
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = lane.poll_commands(&mut context);
        let (_, receipts) = rate_change_blocks(
            &mut mixer,
            &mut lane,
            &mut control,
            seq,
            built_frames,
            applied_frames,
        )
        .await;
        if supports_playback_rate() {
            assert_eq!(receipts, [seq]);
        } else {
            assert!(receipts.is_empty());
        }
        assert!(
            matches!(fixed.read(&mut buffer).expect("direct reader stays independent of warp commands"),
            ReadOutcome::Frames { count, .. } if count.get() == consts::BLOCK_FRAMES * 2)
        );
        assert_eq!(fixed.position(), Duration::from_secs_f64(seconds * 2.0));
    }

    #[kithara::test(native, tokio)]
    async fn a_loaded_track_takes_the_processor_rate() {
        let pools = pools();
        let effective_rate = if supports_playback_rate() { 1.5 } else { 1.0 };
        let shape = StreamShape {
            sample_rate: NonZeroU32::new(consts::SAMPLE_RATE).expect("static sample rate"),
            max_block_frames: NonZeroU32::new(
                u32::try_from(consts::BLOCK_FRAMES).expect("block size fits u32"),
            )
            .expect("static block size"),
        };
        let mut mixer = crate::mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools)
            .expect("offline mixer");
        let first_slot = Slot::new(0);
        let next_slot = Slot::new(1);
        let first_directory = TestTempDir::new();
        std::fs::write(
            first_directory.path().join("first.wav"),
            assets::fixed_constant_wav_cd_half_44100().bytes(),
        )
        .expect("first fixed source");
        let (first, mut first_lane, mut first_control, _first_dir) =
            warped_player_resource(1.0, "first", first_directory).await;
        mixer
            .send(
                When::Next,
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot: first_slot,
                    pcm: first.pcm,
                    segment: SegmentId::FIRST,
                },
            )
            .expect("attach first");
        mixer
            .send(
                When::Next,
                DeckPart::Start {
                    slot: first_slot,
                    fade: Fade::Crossfade(kithara_render::mock::envelope(
                        crate::CrossfadeSettings::default(),
                    )),
                },
            )
            .expect("start first");
        fill(&mut first_lane).await;
        let mut pcm = [[0.0; consts::BLOCK_FRAMES]; 2];
        let [left, right] = &mut pcm;
        mixer
            .block(SessionFrame::new(0), [left, right])
            .expect("first host block");
        let rate_seq = first_control
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: vec![LaneCommand::SetSpeed(SpeedCurve::Constant(1.5))],
                },
            )
            .expect("speed goes to its lane");
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let _ = first_lane.poll_commands(&mut context);
        let block_frames = u32::try_from(consts::BLOCK_FRAMES).expect("block size fits u32");
        assert_eq!(
            block_frames % 2,
            0,
            "chosen speed advances whole source frames"
        );
        let expected_frames = if supports_playback_rate() {
            i64::from(block_frames) * 3 / 2
        } else {
            i64::from(block_frames)
        };
        let (at, notifications) = rate_change_blocks(
            &mut mixer,
            &mut first_lane,
            &mut first_control,
            rate_seq,
            i64::from(block_frames),
            expected_frames,
        )
        .await;
        if supports_playback_rate() {
            assert_eq!(notifications, [rate_seq]);
        } else {
            assert!(notifications.is_empty());
        }

        let next_directory = TestTempDir::new();
        std::fs::write(
            next_directory.path().join("next.wav"),
            assets::fixed_constant_wav_cd_half_44100().bytes(),
        )
        .expect("next fixed source");
        let (next, mut next_lane, _next_control, _next_dir) =
            warped_player_resource(effective_rate, "next", next_directory).await;
        mixer
            .send(
                When::Next,
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot: next_slot,
                    pcm: next.pcm,
                    segment: SegmentId::FIRST,
                },
            )
            .expect("attach next");
        mixer
            .send(
                When::Next,
                DeckPart::Start {
                    slot: next_slot,
                    fade: Fade::Crossfade(kithara_render::mock::envelope(
                        crate::CrossfadeSettings::default(),
                    )),
                },
            )
            .expect("start next");
        fill(&mut first_lane).await;
        fill(&mut next_lane).await;
        let first_position = mixer.ends.snapshot.read().slots[0].position;
        let [left, right] = &mut pcm;
        mixer
            .block(at + FrameCount::new(consts::BLOCK_FRAMES), [left, right])
            .expect("next-track block");
        let snapshot = mixer.ends.snapshot.read();
        assert_eq!(
            ((snapshot.slots[0].position - first_position) * f64::from(consts::SAMPLE_RATE))
                .round()
                .to_i64()
                .expect("fixture source advance fits i64"),
            expected_frames
        );
        assert_eq!(
            (snapshot.slots[1].position * f64::from(consts::SAMPLE_RATE))
                .round()
                .to_i64()
                .expect("fixture source position fits i64"),
            expected_frames
        );
        assert!(first_control.receipts().next().is_none());
        assert_eq!(snapshot.slots[1].state, SlotState::Playing);
    }

    /// Pin (W3 Task 3.3 (b)): a mid-session unload — i.e. dropping the
    /// `Resource` — cancels the whole per-track subtree, not just the `Audio`
    /// half. The per-track token `T` is passed by identity into both the inner
    /// stream (File/Hls) and the `Audio` config; under propagate-down both take
    /// `T.child()`, so `Audio::Drop` alone would only reach its own child and
    /// leave the stream-side fetch loops running. `Resource::Drop` must cancel
    /// `T` so the stream subtree (modelled here by `stream_sub`) is torn down.
    #[kithara::test(native)]
    fn drop_cancels_whole_per_track_subtree_not_just_audio() {
        let track = CancelToken::never();
        let stream_sub = track.child(); // File/Hls subtree F = T.child()
        let audio_sub = track.child(); // Audio subtree A = T.child()

        let resource = ResourceLane::new(EofReader::default(), Some(track.clone()), None);

        assert!(!stream_sub.is_cancelled() && !audio_sub.is_cancelled());
        drop(resource);
        assert!(
            stream_sub.is_cancelled(),
            "unload must cancel the stream-side subtree, not only the Audio half"
        );
        assert!(audio_sub.is_cancelled());
        assert!(track.is_cancelled());
    }

    /// A load whose track is cancelled ends at once, refused `Cancelled`,
    /// without opening its source: whoever sent it does not wait on an open
    /// nobody wants.
    #[kithara::test(tokio)]
    async fn a_cancelled_load_is_refused_without_opening_its_source() {
        let pools = pools();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
        let mut config: ResourceConfig<TestPools> =
            ResourceConfig::for_src(ResourceSrc::Path("/kithara/missing.mp3".into()))
                .store(
                    AssetStore::builder(pools.clone())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build();
        let track = CancelToken::never().child();
        track.cancel();
        config.cancel = Some(track);

        let load = crate::ResourcePrep::builder()
            .worker(worker)
            .build()
            .prepare(
                config,
                &crate::mock::output(None).get(),
                Box::new(AudioObserverSlot::default().relay()),
            )
            .expect("prepared source load")
            .1;
        let (_sender, inbox) = load.lane_channel();
        let refused = load
            .open(Duration::ZERO, LaneStart::default(), inbox)
            .await
            .map(|(opened, _, _)| opened);

        assert!(
            matches!(refused, Err(LoadRefusal::Cancelled)),
            "a cancelled load opened its source: {refused:?}"
        );
    }

    /// An open in flight ends the moment its track is cancelled, refused
    /// `Cancelled`, and gives its worker slot back: the next load opens
    /// instead of finding the worker full.
    #[kithara::test(native, tokio)]
    #[kithara::hang_watchdog(ctx = String)]
    async fn an_open_in_flight_ends_cancelled_and_frees_its_slot() {
        use axum::Router;
        use futures::future;
        use kithara_platform::{time, tokio::sync::mpsc::unbounded_channel};
        use kithara_test_utils::TestHttpServer;

        let (reached_tx, mut reached) = unbounded_channel();
        let server = TestHttpServer::new(Router::new().fallback(move || {
            let reached = reached_tx.clone();
            async move {
                let _ = reached.send(());
                future::pending::<()>().await;
            }
        }))
        .await;
        let pools = pools();
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone())
                .capacity(NonZeroUsize::MIN)
                .build(),
        );
        let load = |src: ResourceSrc, track: CancelToken| {
            let mut config: ResourceConfig<TestPools> = ResourceConfig::for_src(src)
                .downloader(kithara_download::Downloader::new({
                    let config = kithara_download::DownloaderConfig::for_client(
                        kithara_net::HttpClient::new(
                            kithara_net::NetOptions::default(),
                            pools.clone(),
                            CancelToken::never(),
                        ),
                    );
                    #[cfg(not(target_arch = "wasm32"))]
                    let config =
                        config.runtime(kithara_platform::tokio::runtime::Handle::current());
                    config.build()
                }))
                .store(
                    AssetStore::builder(pools.clone())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build();
            config.cancel = Some(track);
            let load = crate::ResourcePrep::builder()
                .worker(worker.clone())
                .build()
                .prepare(
                    config,
                    &crate::mock::output(None).get(),
                    Box::new(AudioObserverSlot::default().relay()),
                )
                .expect("prepared source load")
                .1;
            let (sender, inbox) = load.lane_channel();
            async move {
                let opened = load
                    .open(Duration::ZERO, LaneStart::default(), inbox)
                    .await
                    .map(|(opened, _, _)| opened);
                drop(sender);
                opened
            }
        };
        let track = CancelToken::never().child();
        let stalled = load(
            ResourceSrc::parse(server.url("/stalled.mp3").as_str()).expect("a test URL"),
            track.clone(),
        );
        let cancel_once_reached = async {
            reached.recv().await.expect("the server holds its sender");
            track.cancel();
        };

        hang_tick!("stalled source awaits its request and cancellation".to_owned());
        let (refused, ()) = time::timeout(
            Duration::from_secs(2).min(__hang_detector.remaining()),
            future::join(stalled, cancel_once_reached),
        )
        .await
        .expect("a cancelled open ends");
        hang_reset!();
        assert!(
            matches!(refused, Err(LoadRefusal::Cancelled)),
            "a cancelled open answered otherwise: {refused:?}"
        );

        let next = load(
            ResourceSrc::Path("/kithara/missing.mp3".into()),
            CancelToken::never().child(),
        )
        .await;
        assert!(
            matches!(next, Err(LoadRefusal::Open(_))),
            "the cancelled open kept its worker slot: {next:?}"
        );
    }

    /// A resource with no per-track cancel wired in (custom reader) drops
    /// without panicking and cancels nothing.
    #[kithara::test(native)]
    fn drop_without_cancel_is_passive() {
        let resource = ResourceLane::new(EofReader::default(), None, None);
        drop(resource);
    }

    #[kithara::test(native)]
    fn drop_cancels_before_inner_reader_teardown() {
        let track = CancelToken::never();
        let state = Arc::new(AtomicU8::new(consts::NOT_DROPPED));
        let reader = EofReader::with_drop_probe(track.clone(), Arc::clone(&state));
        let resource = ResourceLane::new(reader, Some(track), None);

        drop(resource);

        assert_eq!(state.load(Ordering::SeqCst), consts::DROPPED_AFTER_CANCEL);
    }

    #[kithara::test(native)]
    fn reader_unwrap_disarms_resource_cancel() {
        let track = CancelToken::never();
        let state = Arc::new(AtomicU8::new(consts::NOT_DROPPED));
        let reader = EofReader::with_drop_probe(track.clone(), Arc::clone(&state));
        let resource = Resource::from_reader(reader, None);
        let lane = ResourceLane::new(EofReader::default(), Some(track.clone()), None);

        let reader: Box<dyn AudioReader> = resource.into();

        assert!(!track.is_cancelled());
        assert_eq!(state.load(Ordering::SeqCst), consts::NOT_DROPPED);

        drop(reader);

        assert!(!track.is_cancelled());
        assert_eq!(state.load(Ordering::SeqCst), consts::DROPPED_BEFORE_CANCEL);
        drop(lane);
        assert!(track.is_cancelled());
    }

    #[kithara::test(native, tokio)]
    async fn seek_withdraws_the_resident_warp_context() {
        let shape = StreamShape::new(
            NonZeroU32::MIN,
            NonZeroU32::new(consts::SAMPLE_RATE).expect("static sample rate"),
        );
        let mut mixer = crate::mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools())
            .expect("offline mixer");
        let slot = Slot::new(0);
        let directory = TestTempDir::new();
        std::fs::write(
            directory.path().join("seek.wav"),
            assets::fixed_constant_wav_cd_half_1().bytes(),
        )
        .expect("one-frame fixed source");
        let (opened, mut lane, _control, _dir) =
            warped_player_resource(1.0, "seek", directory).await;
        crate::mock::preload_lane(&mut lane)
            .await
            .expect("preloaded lane");
        mixer
            .send(
                When::Next,
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot,
                    pcm: opened.pcm,
                    segment: SegmentId::FIRST,
                },
            )
            .expect("attach first segment");
        mixer
            .send(
                When::Next,
                DeckPart::Start {
                    slot,
                    fade: Fade::Declick,
                },
            )
            .expect("start first segment");
        let mut pcm = [[0.0; 1]; 2];
        let [left, right] = &mut pcm;
        mixer
            .block(SessionFrame::new(0), [left, right])
            .expect("present first segment");
        assert!(mixer.ends.snapshot.read().slots[0].mark.is_some());

        mixer
            .send(
                When::Next,
                DeckPart::Adopt {
                    slot,
                    segment: SegmentId::FIRST.next(),
                },
            )
            .expect("adopt seek segment before its PCM arrives");
        let [left, right] = &mut pcm;
        mixer
            .block(SessionFrame::new(1), [left, right])
            .expect("withdraw the old segment");

        assert!(mixer.ends.snapshot.read().slots[0].mark.is_none());
    }
}
