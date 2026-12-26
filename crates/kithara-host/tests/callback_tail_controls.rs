#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara_events::{EventBus, EventReceiver};
use kithara_host::{
    Host, HostConfig, HostSettings, HostSettingsControl, PlayError, RealtimeOutput, api::Tempo,
};
use kithara_play::{PlayWorker, PlayWorkerConfig, ResourcePrep, SessionEvent};
use kithara_queue::{Queue, QueueConfig};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
    off_thread::OffThread,
    probe,
    test::usdt,
};

fn session_queue() -> (Queue<TestPools>, EventReceiver<SessionEvent>) {
    let bus = EventBus::default();
    let rx = bus.subscribe::<SessionEvent>();
    let queue = Queue::new(
        QueueConfig::builder()
            .prep(
                ResourcePrep::builder()
                    .bus(bus)
                    .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
                    .build(),
            )
            .build(),
    );
    (queue, rx)
}

fn stream_activation_boundary(trace: &usdt::Scope) -> usize {
    if !cfg!(feature = "usdt") {
        return 0;
    }
    let recorded = trace.events();
    let (index, event) = recorded
        .iter()
        .enumerate()
        .find(|(_, event)| event.target == "kithara_host_probe")
        .expect("host activation probe");
    assert_eq!(event.probe, "start_stream");
    assert_eq!(event.field("sample_rate"), Some(48_000));
    index + 1
}

#[kithara::test]
fn offline_host_with_registered_probes_retains_settings_without_callback_tracing() {
    probe::register_probes();
    let trace = usdt::scope();
    let rate = NonZeroU32::new(48_000).expect("fixture sample rate");
    let mut host = Host::new(
        HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(rate).build())
            .build(),
    )
    .expect("fixture offline host");
    assert_eq!(host.output_sample_rate().output(), 48_000);
    assert!(host.output_device().active.is_none());
    host.set_tempo(Tempo::new(96.0).expect("fixture tempo"))
        .expect("set offline tempo");
    assert_eq!(host.tempo().beats_per_minute(), 96.0);
    let (queue, _rx) = session_queue();
    let owned = host
        .insert(queue)
        .expect("host registers the session event bus");
    let after_start = stream_activation_boundary(&trace);
    assert!(!host.is_empty());
    host.remove(&owned).expect("remove player");
    let recorded = trace.events();
    drop(trace);
    assert!(
        recorded
            .iter()
            .skip(after_start)
            .all(|event| event.target != "kithara_host_probe")
    );
}

#[kithara::test(native, tokio)]
async fn null_realtime_host_with_registered_probes_keeps_active_device_empty_without_callback_tracing()
 {
    probe::register_probes();
    let host = OffThread::spawn("null-callback-tail-control", || {
        let trace = usdt::scope();
        let rate = NonZeroU32::new(48_000).expect("fixture sample rate");
        let config = HostConfig::builder(pools())
            .output(RealtimeOutput::Null)
            .output_block_frames(NonZeroU32::new(128).expect("fixture block"))
            .settings(HostSettings::builder().sample_rate(rate).build())
            .build();
        let mut host = Host::<TestPools>::new(config)?;
        let (queue, _rx) = session_queue();
        let owned = host.insert(queue)?;
        let after_start = stream_activation_boundary(&trace);
        host.set_tempo(Tempo::new(110.0).expect("fixture tempo"))?;
        assert!(host.output_device().active.is_none());
        assert_eq!(host.output_sample_rate().output(), 48_000);
        assert!(!host.is_empty());
        host.remove(&owned)?;
        let recorded = trace.events();
        drop(trace);
        assert!(
            recorded
                .iter()
                .skip(after_start)
                .all(|event| event.target != "kithara_host_probe")
        );
        Ok::<_, PlayError>(host)
    })
    .await
    .expect("null host control");
    host.close().await;
}
