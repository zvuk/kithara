use std::num::NonZeroU32;

use kithara_play::PlayError;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

use super::*;
use crate::{HostSettings, RealtimeOutput};

#[kithara::test]
fn realtime_config_preserves_output_block_default_and_allows_override() {
    let default = HostConfig::builder(pools()).build();
    let output_block_frames = match default {
        HostConfig::Realtime {
            output_block_frames,
            ..
        } => output_block_frames,
        #[cfg(feature = "offline")]
        HostConfig::Offline { .. } => panic!("default Host config must be realtime"),
    };
    assert_eq!(output_block_frames, None);

    let frames = NonZeroU32::new(128).expect("test block size is non-zero");
    let configured = HostConfig::builder(pools())
        .output_block_frames(frames)
        .build();
    let output_block_frames = match configured {
        HostConfig::Realtime {
            output_block_frames,
            ..
        } => output_block_frames,
        #[cfg(feature = "offline")]
        HostConfig::Offline { .. } => panic!("realtime builder must create realtime config"),
    };
    assert_eq!(output_block_frames, Some(frames));
}

#[kithara::test]
fn realtime_config_defaults_to_device_output_and_allows_null() {
    let default = HostConfig::builder(pools()).build();
    let output = match default {
        HostConfig::Realtime { output, .. } => output,
        #[cfg(feature = "offline")]
        HostConfig::Offline { .. } => panic!("default Host config must be realtime"),
    };
    assert_eq!(output, RealtimeOutput::Device);

    let null_config = HostConfig::builder(pools())
        .output(RealtimeOutput::Null)
        .build();
    let output = match null_config {
        HostConfig::Realtime { output, .. } => output,
        #[cfg(feature = "offline")]
        HostConfig::Offline { .. } => panic!("realtime builder must create realtime config"),
    };
    assert_eq!(output, RealtimeOutput::Null);
}

#[kithara::test]
fn host_root_owns_the_configured_sample_rate() {
    let sample_rate = NonZeroU32::new(48_000).expect("test sample rate is non-zero");
    let config = HostConfig::builder(pools())
        .settings(HostSettings::builder().sample_rate(sample_rate).build())
        .build();
    let root = Host::<TestPools>::session_root(config.settings(), None).expect("host root");

    assert_eq!(root.view.grid().axis().sample_rate(), sample_rate);
}

#[kithara::test(native)]
#[case::maximum(768_001, 48_000, "max_sample_rate")]
#[case::starting_rate(96_000, 96_001, "sample_rate")]
fn realtime_host_refuses_sample_rates_out_of_bounds(
    #[case] max: u32,
    #[case] start: u32,
    #[case] field: &str,
) {
    let max = NonZeroU32::new(max).expect("configured maximum");
    let start = NonZeroU32::new(start).expect("starting rate");
    let config = HostConfig::builder(pools())
        .max_sample_rate(max)
        .settings(HostSettings::builder().sample_rate(start).build())
        .build();

    let refused = Host::<TestPools>::new(config).err();
    assert!(
        matches!(&refused, Some(PlayError::InvalidParameter { name, .. }) if name == field),
        "{refused:?}"
    );
}

#[cfg(feature = "offline")]
#[kithara::test(native, tokio)]
async fn hosts_report_their_configured_session_mode() {
    use kithara_test_utils::{bufpool::pools, off_thread::OffThread};

    let hosts = OffThread::spawn("host-session-modes", || {
        let realtime = Host::<TestPools>::new(HostConfig::builder(pools()).build())?;
        let offline = Host::new(HostConfig::offline(pools()).build())?;
        assert!(!realtime.is_offline());
        assert!(offline.is_offline());
        Ok::<_, PlayError>((realtime, offline))
    })
    .await
    .expect("both session modes start without an audio device");
    hosts.close().await;
}

#[cfg(feature = "offline")]
#[kithara::test(native, tokio)]
#[kithara::hang_watchdog]
async fn an_offline_deck_publishes_owner_commands_without_a_render_pull() {
    use kithara_platform::time::{self, Duration, WallInstant};
    use kithara_play::{PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep};
    use kithara_queue::{Queue, QueueConfig};
    use kithara_test_utils::off_thread::OffThread;

    let host = OffThread::spawn("offline-publication", || {
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let mut host = Host::new(HostConfig::offline(worker.pools().clone()).build())?;
        let prep = ResourcePrep::builder().worker(worker).build();
        let deck = host.insert(Queue::new(QueueConfig::builder().prep(prep).build()))?;
        assert!(!host.is_empty(), "registration publishes before its answer");
        Ok::<_, PlayError>((host, deck))
    })
    .await
    .expect("offline host starts");
    let queue = host.call(|(_, deck)| deck.control().clone()).await;
    let track = host
        .call(|(_, deck)| deck.control().append("file:///unopened.wav"))
        .await
        .expect("append accepted");
    let started = WallInstant::now();
    loop {
        hang_tick!();
        if queue.tracks().iter().any(|entry| entry.id == track) && queue.sample_rate() != 0 {
            hang_reset!();
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the offline owner publishes without rendering"
        );
        let mut pause = Duration::ZERO;
        hang_park!(|remaining: Duration| pause = remaining.min(Duration::from_millis(1)));
        time::sleep(pause).await;
    }
    host.close().await;
}

#[cfg(not(target_arch = "wasm32"))]
mod null_output_support {
    use std::{
        num::NonZeroU32,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use kithara_output::{LiveOutput, OutputGroup};
    use kithara_platform::time::{self, Duration, WallInstant};
    use kithara_play::{PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep};
    use kithara_queue::{Queue, QueueConfig};
    use kithara_signal::AudioSpec;
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
        off_thread::OffThread,
    };

    use crate::{Host, HostConfig, HostOwned, HostSettings, RealtimeOutput, api::Tap};

    struct CountingOutput(Arc<AtomicUsize>);

    impl LiveOutput for CountingOutput {
        fn reconfigure(&mut self, _spec: AudioSpec) {}

        fn write_stereo(&mut self, frames: usize, _left: &[f32], _right: &[f32]) {
            self.0.fetch_add(frames, Ordering::SeqCst);
        }
    }

    pub(super) async fn start_null_host(
        name: &'static str,
        output_block_frames: Option<NonZeroU32>,
        settings: HostSettings,
    ) -> (
        OffThread<(Host<TestPools>, HostOwned<Queue<TestPools>>)>,
        Arc<AtomicUsize>,
    ) {
        let rendered = Arc::new(AtomicUsize::new(0));
        let rendered_tap = Arc::clone(&rendered);
        let host = OffThread::spawn(name, move || {
            let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
            let config = HostConfig::builder(worker.pools().clone())
                .output(RealtimeOutput::Null)
                .maybe_output_block_frames(output_block_frames)
                .settings(settings)
                .build();
            let mut host = Host::<TestPools>::new(config)?;
            assert!(!host.is_offline());
            let mut group = OutputGroup::new();
            group.push(CountingOutput(rendered_tap));
            host.attach_outputs(Tap::Output, group)?;
            let prep = ResourcePrep::builder().worker(worker).build();
            let deck = host.insert(Queue::new(QueueConfig::builder().prep(prep).build()))?;
            Ok::<_, PlayError>((host, deck))
        })
        .await
        .expect("null realtime host starts");
        (host, rendered)
    }

    #[kithara::hang_watchdog]
    pub(super) async fn wait_for_rendered(
        rendered: &AtomicUsize,
        target: usize,
        timeout: Duration,
        label: &str,
    ) {
        let started = WallInstant::now();
        while rendered.load(Ordering::SeqCst) < target {
            hang_tick!();
            assert!(
                started.elapsed() < timeout,
                "{label} after {:?}",
                started.elapsed()
            );
            let mut pause = Duration::ZERO;
            hang_park!(|remaining: Duration| pause = remaining.min(Duration::from_millis(5)));
            time::sleep(pause).await;
            hang_reset!();
        }
    }
}

#[kithara::test(native, tokio)]
async fn null_realtime_output_advances_frames_and_survives_route_restart() {
    use std::sync::atomic::Ordering;

    use kithara_platform::time::Duration;

    let (host, rendered) = null_output_support::start_null_host(
        "null-realtime-restart",
        None,
        HostSettings::default(),
    )
    .await;

    null_output_support::wait_for_rendered(
        &rendered,
        2_048,
        Duration::from_secs(2),
        "null realtime output did not advance frames before restart",
    )
    .await;

    host.call(|(host, _)| host.invalidate_audio_route("null output restart"))
        .await
        .expect("null realtime route restart");

    let after_restart = rendered.load(Ordering::SeqCst);
    null_output_support::wait_for_rendered(
        &rendered,
        after_restart + 1_024,
        Duration::from_secs(2),
        "null realtime output did not advance frames after restart",
    )
    .await;

    host.call(|(host, deck)| host.remove(deck))
        .await
        .expect("remove deck from null realtime host");
    assert!(host.call(|(host, _)| host.is_empty()).await);
    host.close().await;
}

#[kithara::test(native, tokio, flash(false))]
async fn null_realtime_output_paces_blocks_in_real_time() {
    use kithara_platform::time::{Duration, WallInstant};

    let sample_rate = NonZeroU32::new(48_000).expect("test sample rate is non-zero");
    let block_frames = NonZeroU32::new(512).expect("test block size is non-zero");
    let started = WallInstant::now();

    let (host, rendered) = null_output_support::start_null_host(
        "null-realtime-pacing",
        Some(block_frames),
        HostSettings::builder().sample_rate(sample_rate).build(),
    )
    .await;

    null_output_support::wait_for_rendered(
        &rendered,
        5_120,
        Duration::from_millis(800),
        "null realtime pacer took too long",
    )
    .await;

    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(50) && elapsed < Duration::from_millis(800),
        "expected paced 10-block duration within 50ms..800ms, got {elapsed:?}"
    );

    host.call(|(host, deck)| host.remove(deck))
        .await
        .expect("remove deck from paced realtime host");
    host.close().await;
}

#[kithara::test]
fn realtime_builder_retains_physical_output_selection() {
    let selection =
        crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from("usb:42".to_owned()));
    let config = HostConfig::builder(pools())
        .output_device(selection.clone())
        .build();
    let output_device = match config {
        HostConfig::Realtime { output_device, .. } => output_device,
        #[cfg(feature = "offline")]
        HostConfig::Offline { .. } => panic!("realtime configuration"),
    };
    assert_eq!(output_device, selection);
}
