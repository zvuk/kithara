#![cfg(not(any(target_arch = "wasm32", target_os = "android")))]

use std::{
    env, io,
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use kithara::{
    assets::{AssetResource, AssetResourceState, AssetSource, AssetStore, ReadSide, ResourceKey},
    broadcast::{Broadcast, BroadcastConfig},
    command::When,
    effects::MasterFx,
    encode::EncodeConfig,
    host::{
        FxParamChange, Host, HostConfig, HostSettings, HostSettingsControl, MetronomeConfigControl,
        Tap, production_master_fx,
    },
    output::{LiveOutput, OfflineRenderError, OfflineRenderRequest, OfflineRenderer, OutputGroup},
    platform::{CancelScope, time::Duration, tokio::task::spawn_blocking},
    play::{FxSlotAddress, FxSlotChange, FxSlotEdit, SessionDuckingMode},
    record::{
        LiveRecorder, LiveRecordingConfig, PartSinkFactory, RecordingConfig, RecordingCore,
        RecordingSink,
        assets::{AssetPartSink, AssetPartSinkError},
    },
    signal::AudioSpec,
    worker::{Worker, WorkerConfig},
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    kithara, memory_asset_store,
    offline::{ROOMY_CAPACITY, render_blocks},
};
use kithara_test_utils::wait_until_blocking;

use crate::send_fx::master_mix;

const CHANNELS: u16 = 2;

struct FailingPartSink(AssetPartSink<TestPools>);

impl RecordingSink for FailingPartSink {
    type Error = io::Error;
    type Output = ();

    fn abort(&mut self) {
        self.0.abort();
    }

    fn commit(&mut self, _final_len: u64) -> Result<Self::Output, Self::Error> {
        Err(io::Error::other("injected recording sink commit"))
    }

    fn write_at(&mut self, _offset: u64, _bytes: &[u8]) -> Result<(), Self::Error> {
        Err(io::Error::other("injected recording sink failure"))
    }
}

struct OfflineRecordingArtifact;

fn recording_key(store: &AssetStore<TestPools>, name: &str) -> ResourceKey {
    let source = AssetSource::Local {
        path: env::temp_dir().join("kithara-offline-rendering-test"),
    };
    store
        .scope::<OfflineRecordingArtifact>(&source)
        .and_then(|scope| {
            scope.key(&AssetResource::Named {
                namespace: "offline-rendering".to_owned(),
                name: name.to_owned(),
            })
        })
        .unwrap_or_else(|error| panic!("offline recording key: {error}"))
}

fn recording_config(sample_rate: u32, packet_frames: usize) -> RecordingConfig {
    RecordingConfig::builder()
        .encode(
            EncodeConfig::builder()
                .sample_rate(sample_rate)
                .channels(CHANNELS)
                .packet_frames(packet_frames)
                .build(),
        )
        .build()
}

fn offline_render(sample_rate: NonZeroU32, frames: u64) -> (Host<TestPools>, OfflineRenderRequest) {
    let spec = AudioSpec::stereo(sample_rate);
    let session = HostConfig::offline(pools())
        .settings(HostSettings::builder().sample_rate(sample_rate).build())
        .build();
    let host = Host::new(session).unwrap_or_else(|error| panic!("create offline Host: {error}"));
    let request = OfflineRenderRequest::builder()
        .spec(spec)
        .frames(0..frames)
        .build();
    (host, request)
}

#[kithara::test(native, timeout(Long))]
fn offline_renderer_publishes_only_complete_recordings() {
    let sample_rate = NonZeroU32::new(48_000).expect("test sample rate");
    let frames = 8;
    let store = memory_asset_store();
    let config = recording_config(sample_rate.get(), 1);
    let success_key = recording_key(&store, "success.wav");
    let cancelled_key = recording_key(&store, "cancelled.wav");
    let failed_key = recording_key(&store, "failed.wav");

    let (mut success_host, success_request) = offline_render(sample_rate, frames);
    let success_sink = AssetPartSink::acquire(&store, &success_key)
        .unwrap_or_else(|error| panic!("acquire success sink: {error}"));
    let mut success = RecordingCore::new(&config, success_sink, Some(frames))
        .unwrap_or_else(|error| panic!("open success recording: {error}"));
    let success_cancel = CancelScope::new(None);
    let report = success_host
        .render(&success_request, &success_cancel.token(), &mut success)
        .unwrap_or_else(|error| panic!("render success recording: {error}"));
    assert_eq!(report.frames, frames);
    let reader = success
        .finish()
        .unwrap_or_else(|error| panic!("finish success recording: {error}"));
    let expected_len = 44 + frames * u64::from(CHANNELS) * 4;
    assert_eq!(reader.len(), Some(expected_len));
    let mut header = [0_u8; 44];
    let read = reader
        .read_at(0, &mut header)
        .unwrap_or_else(|error| panic!("read success recording: {error}"));
    assert_eq!(read, header.len());
    assert_eq!(&header[0..4], b"RIFF");
    assert_eq!(&header[8..12], b"WAVE");
    assert_eq!(u16::from_le_bytes([header[20], header[21]]), 3);
    assert!(matches!(
        store.resource_state(&success_key),
        Ok(AssetResourceState::Committed {
            final_len: Some(len)
        }) if len == expected_len
    ));

    let (mut cancelled_host, cancelled_request) = offline_render(sample_rate, frames);
    let cancelled_sink = AssetPartSink::acquire(&store, &cancelled_key)
        .unwrap_or_else(|error| panic!("acquire cancelled sink: {error}"));
    let mut cancelled = RecordingCore::new(&config, cancelled_sink, Some(frames))
        .unwrap_or_else(|error| panic!("open cancelled recording: {error}"));
    let cancelled_scope = CancelScope::new(None);
    cancelled_scope.cancel();
    assert!(matches!(
        cancelled_host.render(&cancelled_request, &cancelled_scope.token(), &mut cancelled),
        Err(OfflineRenderError::Cancelled { rendered_frames: 0 })
    ));
    drop(cancelled);
    assert_eq!(
        store
            .resource_state(&cancelled_key)
            .unwrap_or_else(|error| panic!("cancelled resource state: {error}")),
        AssetResourceState::Missing
    );

    let (mut failed_host, failed_request) = offline_render(sample_rate, frames);
    let failed_sink = AssetPartSink::acquire(&store, &failed_key).map_or_else(
        |error| panic!("acquire failing sink: {error}"),
        FailingPartSink,
    );
    let mut failed = RecordingCore::new(&config, failed_sink, Some(frames))
        .unwrap_or_else(|error| panic!("open failing recording: {error}"));
    assert!(matches!(
        failed_host.render(
            &failed_request,
            &CancelScope::new(None).token(),
            &mut failed
        ),
        Err(OfflineRenderError::Sink {
            rendered_frames: 0,
            ..
        })
    ));
    assert_eq!(
        store
            .resource_state(&failed_key)
            .unwrap_or_else(|error| panic!("failed resource state: {error}")),
        AssetResourceState::Missing
    );
}

fn wav_samples(reader: &impl ReadSide) -> Vec<f32> {
    let len = reader
        .len()
        .unwrap_or_else(|| panic!("committed recording length"));
    let mut bytes = vec![0_u8; usize::try_from(len).expect("recording length fits usize")];
    let read = reader
        .read_at(0, &mut bytes)
        .unwrap_or_else(|error| panic!("read recording: {error}"));
    assert_eq!(read, bytes.len());
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    bytes[44..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_le_bytes(*sample))
        .collect()
}

struct MasterParts(AssetStore<TestPools>);

impl PartSinkFactory for MasterParts {
    type Sink = AssetPartSink<TestPools>;

    fn open(&mut self, part: u64) -> Result<Self::Sink, AssetPartSinkError> {
        let key = recording_key(&self.0, &format!("master-{part}.wav"));
        AssetPartSink::acquire(&self.0, &key)
    }
}

async fn take(processed: bool, outputs: Option<OutputGroup>) -> Vec<f32> {
    let (harness, second) = master_mix(production_master_fx(), SessionDuckingMode::Off).await;
    let host = harness.host();
    if processed {
        let slot = FxSlotAddress::Master(2);
        let amount = FxSlotChange {
            slot,
            edit: FxSlotEdit::Control(
                MasterFx::Glue,
                FxParamChange {
                    index: 0,
                    value: 1.0,
                },
            ),
        };
        let enable = FxSlotChange {
            slot,
            edit: FxSlotEdit::Switch(true),
        };
        host.fx(When::Next, vec![amount, enable])
            .await
            .expect("enable Glue");
    }
    let click = outputs.is_some();
    host.with(move |host| host.metronome().set_enabled(click))
        .await
        .expect("set metronome");
    let mut tap = if let Some(outputs) = outputs {
        host.attach_outputs(Tap::Master, outputs)
            .await
            .expect("master fanout");
        None
    } else {
        Some(
            host.attach_tap(Tap::Master, ROOMY_CAPACITY)
                .await
                .expect("reference master"),
        )
    };
    let mut samples = render_blocks(&harness, 32).await;
    host.with(|host| host.set_master_volume(0.0))
        .await
        .expect("mute both feeds");
    samples.extend(render_blocks(&harness, 32).await);
    if let Some(master) = &mut tap {
        assert_eq!(master.drain(), samples);
    }
    host.detach_tap(Tap::Master).await.expect("release master");
    assert_eq!(harness.metrics().underruns(), 0);
    drop(second);
    harness.close().await;
    samples
}

struct CheckedFeed<O> {
    output: O,
    reference: Vec<f32>,
    matched: Arc<AtomicUsize>,
    cursor: usize,
}

impl<O: LiveOutput> LiveOutput for CheckedFeed<O> {
    fn reconfigure(&mut self, spec: AudioSpec) {
        self.output.reconfigure(spec);
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        let end = self.cursor + 2 * frames;
        let samples = left
            .iter()
            .zip(right)
            .take(frames)
            .flat_map(|(&l, &r)| [l, r]);
        let matches = self
            .reference
            .get(self.cursor..end)
            .is_some_and(|expected| samples.eq(expected.iter().copied()));
        if matches && self.matched.load(Ordering::Relaxed) == self.cursor / 2 {
            self.matched.store(end / 2, Ordering::Relaxed);
        } else {
            self.matched.store(usize::MAX, Ordering::Relaxed);
        }
        self.cursor = end;
        self.output.write_stereo(frames, left, right);
    }
}

#[kithara::test(tokio, timeout(Heavy))]
async fn master_fanout_records_and_broadcasts_the_processed_sum_without_the_click() {
    let dry = take(false, None).await;
    let reference = take(true, None).await;
    assert_eq!(dry.len(), reference.len());
    assert!(
        dry.iter()
            .zip(&reference)
            .any(|(a, b)| (a - b).abs() > 0.01)
    );
    assert!(reference.iter().any(|sample| sample.abs() > 0.01));

    let store = memory_asset_store();
    let worker = Worker::new(WorkerConfig::new());
    let capacity = NonZeroUsize::new(65_536).expect("two takes");
    let recorder =
        LiveRecordingConfig::builder(worker.clone(), pools(), MasterParts(store.clone()))
            .recording(recording_config(44_100, 512))
            .buffer_frames(capacity)
            .build();
    let (record, recording) = LiveRecorder::start(recorder).expect("start recorder");
    let scope = CancelScope::new(None);
    let config = BroadcastConfig::builder(worker, pools())
        .cancel(scope.token())
        .sample_rate(44_100)
        .channels(CHANNELS)
        .segment_target(Duration::from_millis(500))
        .buffer_frames(capacity)
        .build();
    let (broadcast, stream) = Broadcast::start(config).expect("loopback broadcast");
    recording.set_pre_gain(0.5);
    let mut group = OutputGroup::new();
    group.push(record);
    let matched = Arc::new(AtomicUsize::new(0));
    group.push(CheckedFeed {
        output: broadcast,
        reference: reference.clone(),
        matched: Arc::clone(&matched),
        cursor: 0,
    });
    let monitor = take(true, Some(group)).await;
    assert_eq!(monitor.len(), reference.len());
    let clicks = monitor
        .iter()
        .zip(&reference)
        .filter(|(a, b)| a != b)
        .count();
    assert!((1..reference.len()).contains(&clicks));

    let muted = reference.len() * 3 / 4;
    assert!(reference[muted..].iter().all(|s| *s == 0.0));
    let frames = reference.len() / usize::from(CHANNELS);
    assert_eq!(matched.load(Ordering::Relaxed), frames);
    spawn_blocking(move || {
        stream.stop();
        let status = stream.status();
        assert_eq!(status.dropped_samples, 0);
        assert!(status.last_error.is_none(), "{status:?}");
        assert!(status.segments > 0 && !status.is_live);
        wait_until_blocking(Duration::from_secs(10), "master recording", || {
            let Some(result) = recording.finish() else {
                return false;
            };
            let report = result.expect("commit master recording");
            assert_eq!(report.parts, 1);
            assert_eq!(report.frames, u64::try_from(frames).expect("frame count"));
            true
        })
        .expect("recorder drained");
    })
    .await
    .expect("drain output workers");
    let key = recording_key(&store, "master-1.wav");
    let reader = store.open_resource(&key, None).expect("master WAV");
    let recorded = wav_samples(&reader);
    assert_eq!(recorded.len(), reference.len());
    assert!(
        recorded
            .into_iter()
            .eq(reference.iter().map(|sample| sample * 0.5)),
        "only the file takes the recorder gain"
    );
}
