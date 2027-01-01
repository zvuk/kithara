use std::{io, num::NonZeroUsize};

use kithara::{
    analysis::{
        AnalysisDemand, AnalysisOutcome, AnalysisToken, AnalysisWorker, AnalysisWorkerConfig,
        AnalyzerBuilder, BeatAnalysisConfig,
    },
    assets::{AssetStore, StorageBackend},
    audio::AudioDecoderConfig,
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken, thread,
        tokio::{runtime::Handle, select},
    },
    play::{PlaybackResamplerBackend, Resource, ResourceConfig},
};

use crate::{
    RunError,
    input::{self, Args, Artifact, Track, energy_windows},
    pools::{self, AnalyzePools, Pools},
};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct OpenError(String);

pub(crate) struct Engine {
    backend: DecoderBackend,
    worker: AnalysisWorker,
    store: AssetStore<AnalyzePools>,
    cancel: CancelToken,
    downloader: Downloader,
    pools: Pools,
}

impl Engine {
    pub(crate) async fn analyze(&self, track: &Track) -> Result<AnalysisOutcome, OpenError> {
        let resource = select! {
            biased;
            () = self.cancel.cancelled() => return Ok(AnalysisOutcome::Cancelled { last: None }),
            result = self.open(track) => result,
        };
        if self.cancel.is_cancelled() {
            return Ok(AnalysisOutcome::Cancelled { last: None });
        }
        let resource = resource?;
        let rate = resource.spec().sample_rate;
        let (results, producer, completion) = self
            .worker
            .analyze(
                resource.into(),
                AnalysisToken::from(track.id.as_str()),
                rate,
                0,
                AnalysisDemand::ALL,
            )
            .map_err(|error| OpenError(error.to_string()))?;
        drop(results);
        drop(producer);
        Ok(completion.outcome().await)
    }

    async fn open(&self, track: &Track) -> Result<Resource, OpenError> {
        let src = input::source(&track.src).map_err(OpenError)?;
        let config = ResourceConfig::<AnalyzePools>::for_src(src)
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(self.backend)
                    .gapless_mode(GaplessMode::Disabled)
                    .build(),
            )
            .store(self.store.clone())
            .downloader(self.downloader.clone())
            .cancel(self.cancel.child())
            .build();
        let mut resource = Resource::open(config, self.worker.wake_handle(), self.pools.clone())
            .await
            .map_err(|error| OpenError(error.to_string()))?;
        resource
            .preload()
            .await
            .map_err(|error| OpenError(error.to_string()))?;
        Ok(resource)
    }

    pub(crate) fn try_new(
        args: &Args,
        jobs: NonZeroUsize,
        cancel: CancelToken,
    ) -> Result<Self, RunError> {
        let parallelism = available_parallelism()?;
        let pools = pools::build(jobs)?;
        let beat_config = beat_analysis_config(args, jobs, parallelism)?;
        let mut builder =
            AnalyzerBuilder::<PlaybackResamplerBackend, AnalyzePools>::new(pools.clone());
        let has_energy = args.artifacts.contains(&Artifact::Energy);
        let has_loudness = args.artifacts.contains(&Artifact::Loudness);
        for artifact in &args.artifacts {
            builder = match artifact {
                Artifact::Waveform => builder.with_waveform(args.waveform_fold),
                Artifact::Beat => builder.with_beat().with_beat_config(beat_config.clone()),
                Artifact::Key => builder.with_key(),
                Artifact::Energy => {
                    builder.with_energy_windows(energy_windows(args.energy_step_ms))
                }
                Artifact::Loudness => builder.with_loudness(),
                Artifact::Bounds => {
                    if has_energy || has_loudness {
                        builder
                    } else {
                        builder.with_loudness()
                    }
                }
            };
        }
        let worker = AnalysisWorker::try_new(
            AnalysisWorkerConfig::for_builder(builder)
                .max_compute_tasks(parallelism)
                .cancel(cancel.clone())
                .build(),
        )
        .map_err(|error| RunError::BeatInit(error.to_string()))?;
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Memory)
            .build();
        let client = HttpClient::new(NetOptions::default(), pools.clone(), cancel.child());
        let downloader = Downloader::new(
            DownloaderConfig::for_client(client)
                .runtime(Handle::current())
                .cancel(cancel.child())
                .build(),
        );
        Ok(Self {
            backend: input::decoder_backend(args),
            worker,
            store,
            cancel,
            downloader,
            pools,
        })
    }
}

pub(crate) fn jobs(args: &Args) -> Result<NonZeroUsize, RunError> {
    args.jobs.map_or_else(available_parallelism, Ok)
}

fn available_parallelism() -> Result<NonZeroUsize, RunError> {
    thread::available_parallelism()
        .ok_or_else(|| io::Error::other("processor count unavailable").into())
}

fn beat_analysis_config(
    args: &Args,
    jobs: NonZeroUsize,
    parallelism: NonZeroUsize,
) -> Result<BeatAnalysisConfig<PlaybackResamplerBackend>, RunError> {
    let builder = BeatAnalysisConfig::<PlaybackResamplerBackend>::builder()
        .resampler_backend(PlaybackResamplerBackend::default());
    #[cfg(any(
        feature = "beat-nn-small",
        feature = "beat-nn-full",
        feature = "beat-nn-full-int8",
        feature = "beat-cuda"
    ))]
    let rten_threads = if jobs.get() > 1 {
        NonZeroUsize::new((parallelism.get() / jobs.get()).max(1))
    } else {
        None
    };
    #[cfg(not(any(
        feature = "beat-nn-small",
        feature = "beat-nn-full",
        feature = "beat-nn-full-int8",
        feature = "beat-cuda"
    )))]
    let _ = (args, jobs, parallelism);
    #[cfg(all(
        any(
            feature = "beat-nn-small",
            feature = "beat-nn-full",
            feature = "beat-nn-full-int8"
        ),
        not(feature = "beat-cuda")
    ))]
    let _ = args;
    #[cfg(feature = "beat-cuda")]
    if args.beat_backend == input::BeatBackendArg::Cuda {
        let library_path = args.ort_library.clone().unwrap_or_else(|| {
            kithara::beat::BeatConfig::default()
                .ort_library_path()
                .clone()
        });
        let environment = kithara::beat::ort::init_from(&library_path)
            .map_err(|error| RunError::BeatInit(error.to_string()))?
            .build()
            .map_err(|error| RunError::BeatInit(error.to_string()))?;
        let device_id = i32::try_from(args.cuda_device)
            .map_err(|_| RunError::BeatInit("CUDA device id overflows i32".to_owned()))?;
        let beat = kithara::beat::BeatConfig::builder()
            .backend(kithara::beat::BeatBackend::Cuda { device_id })
            .ort_library_path(library_path)
            .cuda_batch_size(args.cuda_batch_size)
            .tf32(args.cuda_tf32)
            .maybe_rten_threads(rten_threads)
            .build();
        return Ok(builder.beat(beat).cuda_environment(environment).build());
    }
    #[cfg(any(
        feature = "beat-nn-small",
        feature = "beat-nn-full",
        feature = "beat-nn-full-int8",
        feature = "beat-cuda"
    ))]
    let builder = builder.beat(
        kithara::beat::BeatConfig::builder()
            .maybe_rten_threads(rten_threads)
            .build(),
    );
    Ok(builder.build())
}
