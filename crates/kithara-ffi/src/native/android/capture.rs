use std::{
    fmt::Display,
    fs::File,
    io::{Seek, SeekFrom, Write},
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use jni::{Env, objects::JString, sys::jint};
use kithara::{
    assets::StorageBackend,
    host::{HostConfig, HostSettings},
    output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError},
    platform::{
        CancelScope,
        time::{Duration, timeout},
    },
    play::{CrossfadeSettings, PlayWorkerConfig, ResourcePrep, ResourceSrc},
    queue::{QueueConfig, QueueEvent, QueueSettings, TrackStatus},
    signal::AudioSpec,
};
use kithara_config::Configure;
use kithara_signal::ChannelLayout;
use thiserror::Error;
use tracing::info;

use crate::{
    native::pools::{FfiQueue, factory, host},
    pools::{FfiResourceConfig, FfiStore, FfiWorker, build as build_pools},
};

#[derive(Debug, Error)]
pub(super) enum CaptureError {
    #[error(transparent)]
    Jni(#[from] jni::errors::Error),

    #[error("offline capture failed at {operation}: {details}")]
    Step {
        operation: &'static str,
        details: String,
    },
}

impl CaptureError {
    fn step<D: Display>(operation: &'static str, details: D) -> Self {
        Self::Step {
            operation,
            details: details.to_string(),
        }
    }
}

mod consts {
    use super::NonZeroU32;

    pub(super) const BITS_PER_SAMPLE: u16 = 32;
    pub(super) const CHANNELS: u16 = 2;
    pub(super) const SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
        Some(rate) => rate,
        None => unreachable!(),
    };
    pub(super) const WAV_FMT_CHUNK_SIZE: u32 = 16;
    pub(super) const WAV_FORMAT_IEEE_FLOAT: u16 = 3;
    pub(super) const WAV_HEADER_BYTES: u32 = 36;
}

pub(super) fn run(
    env: &mut Env<'_>,
    input: &JString<'_>,
    output: &JString<'_>,
    seconds: jint,
) -> Result<(), CaptureError> {
    let input = PathBuf::from(input.try_to_string(env)?);
    let output = PathBuf::from(output.try_to_string(env)?);
    render(&input, &output, seconds.max(1).unsigned_abs())
}

/// Render through an independent offline Host into a stereo float WAV.
fn render(input: &Path, output: &Path, seconds: u32) -> Result<(), CaptureError> {
    info!(
        input = %input.display(),
        output = %output.display(),
        seconds,
        "offline capture: start"
    );

    let pools = build_pools().map_err(|err| CaptureError::step("buffer-pools", err))?;
    let store = FfiStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let worker = FfiWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .runtime(Some(crate::FFI_RUNTIME.clone()))
            .build(),
    );
    let mut host = host(
        HostConfig::offline(pools)
            .settings(
                HostSettings::builder()
                    .sample_rate(consts::SAMPLE_RATE)
                    .build(),
            )
            .build(),
    )
    .map_err(|err| CaptureError::step("offline-host", err))?;
    let queue = FfiQueue::new(
        QueueConfig::with_factory(factory(host.settings()))
            .prep(
                ResourcePrep::builder()
                    .worker(worker)
                    .block_on_underrun(true)
                    .build(),
            )
            .settings(
                QueueSettings::builder()
                    .crossfade(CrossfadeSettings {
                        duration: 0.0,
                        ..Default::default()
                    })
                    .build(),
            )
            .runtime(crate::FFI_RUNTIME.clone())
            .store(store.clone())
            .should_autoplay(true)
            .build(),
    );
    let member = host
        .insert(queue)
        .map_err(|err| CaptureError::step("queue-insert", err))?;
    let control = member.control();
    let mut events = control.subscribe::<QueueEvent>();
    let config: FfiResourceConfig =
        FfiResourceConfig::for_src(ResourceSrc::Path(input.to_path_buf()))
            .store(store)
            .build();
    let id = control
        .append(config)
        .map_err(|err| CaptureError::step("queue-append", err))?;
    wait_for_track(&mut events, id, input)?;

    let mut file = File::create(output)
        .map_err(|err| CaptureError::step("output-open", format!("{}: {err}", output.display())))?;
    write_wav_header(&mut file, 0).map_err(|err| CaptureError::step("header-write", err))?;
    let target_frames = u64::from(seconds) * u64::from(consts::SAMPLE_RATE.get());
    let request = OfflineRenderRequest::builder()
        .spec(AudioSpec::new(
            ChannelLayout::unspecified(consts::CHANNELS),
            consts::SAMPLE_RATE,
        ))
        .frames(0..target_frames)
        .build();
    let cancel = CancelScope::new(None);
    let mut sink = WavSink {
        file,
        bytes: Vec::new(),
        samples: 0,
    };
    let report = host
        .render(&request, &cancel.token(), &mut sink)
        .map_err(|err| CaptureError::step("render", err))?;
    if report.frames != target_frames
        || sink.samples as u64 != target_frames * u64::from(consts::CHANNELS)
    {
        return Err(CaptureError::step(
            "render",
            format!(
                "incomplete render: frames={} samples={} target={target_frames}",
                report.frames, sink.samples
            ),
        ));
    }
    host.remove(&member)
        .map_err(|err| CaptureError::step("queue-remove", err))?;
    sink.file
        .flush()
        .map_err(|err| CaptureError::step("output-flush", err))?;
    write_wav_header(&mut sink.file, sink.samples)
        .map_err(|err| CaptureError::step("header-rewrite", err))?;
    info!(
        frames = report.frames,
        samples = sink.samples,
        "offline capture: done"
    );
    Ok(())
}

fn wait_for_track(
    events: &mut kithara::events::EventReceiver<QueueEvent>,
    id: kithara::events::TrackId,
    input: &Path,
) -> Result<(), CaptureError> {
    crate::FFI_RUNTIME.block_on(async {
        timeout(Duration::from_secs(20), async {
            loop {
                let event = events
                    .recv()
                    .await
                    .map_err(|err| CaptureError::step("resource-preload", err))?
                    .event;
                match event {
                    QueueEvent::TrackStatusChanged {
                        id: loaded,
                        status: TrackStatus::Loaded,
                    } if loaded == id => return Ok(()),
                    QueueEvent::TrackStatusChanged {
                        id: failed,
                        status: TrackStatus::Failed(reason),
                    } if failed == id => {
                        return Err(CaptureError::step(
                            "resource-preload",
                            format!("{}: {reason}", input.display()),
                        ));
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|err| {
            CaptureError::step("resource-preload", format!("{}: {err}", input.display()))
        })?
    })?;
    Ok(())
}

struct WavSink {
    file: File,
    bytes: Vec<u8>,
    samples: usize,
}

impl RenderSink for WavSink {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.bytes.clear();
        for sample in samples {
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.file
            .write_all(&self.bytes)
            .map_err(RenderSinkError::new)?;
        self.samples += samples.len();
        Ok(())
    }
}

fn write_wav_header(file: &mut File, total_samples: usize) -> std::io::Result<()> {
    let bytes_per_sample = u32::from(consts::BITS_PER_SAMPLE) / 8;
    let channels = u32::from(consts::CHANNELS);
    let data_size = u32::try_from(total_samples)
        .unwrap_or(u32::MAX)
        .saturating_mul(bytes_per_sample);
    let riff_size = consts::WAV_HEADER_BYTES.saturating_add(data_size);
    let byte_rate = consts::SAMPLE_RATE
        .get()
        .saturating_mul(channels)
        .saturating_mul(bytes_per_sample);
    let block_align = (consts::CHANNELS * consts::BITS_PER_SAMPLE) / 8;

    file.seek(SeekFrom::Start(0))?;
    file.write_all(b"RIFF")?;
    file.write_all(&riff_size.to_le_bytes())?;
    file.write_all(b"WAVE")?;

    file.write_all(b"fmt ")?;
    file.write_all(&consts::WAV_FMT_CHUNK_SIZE.to_le_bytes())?;
    file.write_all(&consts::WAV_FORMAT_IEEE_FLOAT.to_le_bytes())?;
    file.write_all(&consts::CHANNELS.to_le_bytes())?;
    file.write_all(&consts::SAMPLE_RATE.get().to_le_bytes())?;
    file.write_all(&byte_rate.to_le_bytes())?;
    file.write_all(&block_align.to_le_bytes())?;
    file.write_all(&consts::BITS_PER_SAMPLE.to_le_bytes())?;

    file.write_all(b"data")?;
    file.write_all(&data_size.to_le_bytes())?;
    Ok(())
}
