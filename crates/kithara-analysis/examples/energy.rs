use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use kithara_analysis::{
    AnalysisDemand, AnalysisOutcome, AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder,
    TrackAnalysis, WeightedPreparation,
};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio::{Audio, AudioConfig};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_file::{File, FileConfig, FileSrc};
use kithara_platform::{CancelScope, CancelToken, sync::Arc, tokio::runtime::Builder};
use kithara_resampler::NoResamplerBackend;
use kithara_stream::WorkerWake;
use kithara_worker::Wake;

#[derive(Pool)]
struct Samples {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

/// Route decoded-source readiness to the analysis dispatcher.
struct SourceWake(Wake);

impl WorkerWake for SourceWake {
    delegate::delegate! {
        to self.0 {
            fn wake(&self);
            fn defer(&self);
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<OsString> = env::args_os().collect();
    let [_, input, output] = args.as_slice() else {
        bail!("usage: energy <local-audio-file> <analysis-document>");
    };
    let scope = CancelScope::new(None);
    let runtime = Builder::new_current_thread().enable_all().build()?;
    let result = runtime.block_on(produce(input.into(), scope.token()));
    scope.cancel();
    let analysis = result?;
    let energy = analysis.energy().context("pass produced no energy map")?;
    let bass_bars = analysis
        .bass_per_bar(-36.0)
        .map(|(revision, bars)| (revision, bars.len()));
    let bass_window = analysis
        .weighted_loudness()
        .and_then(|weighted| {
            let window = weighted.windows().first()?;
            analysis.bass_weighted(window.range(), weighted.revision(), -36.0)
        })
        .map(|(occupancy, power)| (occupancy, power.power()));
    let mut document = Vec::new();
    analysis.write_to(&mut document)?;
    fs::write(output, &document)?;
    writeln!(
        io::stdout().lock(),
        "wrote energy analysis document bytes={} bins={} step={} \
         bass_bars={bass_bars:?} bass_window={bass_window:?}",
        document.len(),
        energy.samples().len(),
        energy.step_frames().get()
    )?;
    Ok(())
}

async fn produce(input: PathBuf, cancel: CancelToken) -> Result<TrackAnalysis> {
    let pools = Samples::builder(OverallBudget(64 * 1024 * 1024))
        .bytes(PoolConfig::builder().max_buffers(32).build())
        .samples(PoolConfig::builder().max_buffers(64).build())
        .build()?;
    let builder = AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_energy()
        .with_local_peak_rms()
        .with_weighted_loudness(WeightedPreparation::new(0, Vec::new())?);
    let worker = AnalysisWorker::new(
        AnalysisWorkerConfig::for_builder(builder)
            .cancel(cancel.clone())
            .build(),
    );
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let file = FileConfig::for_src(FileSrc::Local(input.clone()))
        .store(store)
        .cancel(cancel.clone())
        .build();
    let config = AudioConfig::<File<Samples>, NoResamplerBackend>::for_stream(file)
        .cancel(cancel)
        .build();
    let audio = Audio::prepare(config, Arc::new(SourceWake(worker.wake_handle())), pools).await?;
    let rate = audio.spec().sample_rate;
    let (updates, ingress, completion) = worker.analyze(
        Box::new(audio),
        input.to_string_lossy().into_owned().into(),
        rate,
        0,
        AnalysisDemand::ENERGY
            .union(AnalysisDemand::LOUDNESS)
            .union(AnalysisDemand::LOCAL_PEAK_RMS),
    )?;
    drop(updates);
    drop(ingress);
    match completion.outcome().await {
        AnalysisOutcome::Complete(progress) => Ok(TrackAnalysis::from(progress)),
        outcome => bail!("energy pass did not complete: {outcome:?}"),
    }
}
