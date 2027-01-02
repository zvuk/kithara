use std::num::NonZeroU32;

use kithara_audio::{Audio, AudioObserver, ResamplerBackend};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_hls::Hls;
use kithara_platform::{CancelToken, CancelWakerGuard, sync::Arc, tokio::sync::watch};
use kithara_render::{StreamWake, TrackConfig};

use super::{
    super::{
        ResourceConfig, ResourceLane, ResourceSrc,
        source::{ResolvedSource, SourceProtocol, resolve_source},
    },
    OpenedTrack, Resource, ResourceLoad, ResourceMetadata, ResourceOpenError,
};
use crate::PlayWorker;

struct ProbeWake;

impl kithara_stream::WorkerWake for ProbeWake {
    fn defer(&self) {}

    fn wake(&self) {}
}

impl Resource {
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
                config.src = ResourceSrc::Url(url);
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
                config.src = ResourceSrc::Url(url);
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
}

impl ResourceLoad {
    #[must_use]
    pub fn protocol(&self) -> watch::Receiver<Option<SourceProtocol>> {
        self.protocol
            .clone()
            .unwrap_or_else(|| watch::channel(None).1)
    }

    #[must_use]
    pub(in crate::resource) fn prepared<S, B>(
        config: ResourceConfig<S, B>,
        rate: NonZeroU32,
        track: TrackConfig,
        worker: PlayWorker<S>,
        observer: Box<dyn AudioObserver>,
        cancel_link: Option<CancelWakerGuard>,
    ) -> Self
    where
        B: Default + ResamplerBackend,
        S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    {
        let (protocol_tx, protocol) = watch::channel(SourceProtocol::initial(&config.src));
        let mut load = Self::from_opener(
            worker,
            track,
            rate,
            config.cancel.clone(),
            move |worker, track, position, start, inbox| {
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
                            config.src = ResourceSrc::Url(url);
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
            },
        );
        load.protocol = Some(protocol);
        load
    }
}
