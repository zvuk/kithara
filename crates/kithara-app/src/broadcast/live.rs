use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use kithara::{
    broadcast::{Broadcast, BroadcastHandle},
    output::LiveOutput,
};
#[cfg(test)]
use kithara::{host::Tap, output::OutputGroup};

use super::{
    BroadcastBindMode,
    state::{BroadcastResult, BroadcastTelemetry, Packager},
};
use crate::{
    config::AppBroadcastConfig,
    master_outputs::{MasterOutputsHandle, MasterSlot},
    pools::AppHost,
};

pub(crate) struct Backend;

/// The running stream fed by the Host master-output group.
pub(crate) struct Stream {
    handle: BroadcastHandle,
}

#[cfg(test)]
trait BroadcastHost {
    fn disable_outputs(&self) -> BroadcastResult<()>;
    fn enable_outputs(&self, outputs: OutputGroup) -> BroadcastResult<()>;
    fn measured_sample_rate(&self) -> BroadcastResult<Option<u32>>;
}

#[cfg(test)]
impl BroadcastHost for AppHost {
    fn disable_outputs(&self) -> BroadcastResult<()> {
        AppHost::detach_outputs(self, Tap::Master)?;
        Ok(())
    }

    fn enable_outputs(&self, outputs: OutputGroup) -> BroadcastResult<()> {
        AppHost::attach_outputs(self, Tap::Master, outputs)?;
        Ok(())
    }

    fn measured_sample_rate(&self) -> BroadcastResult<Option<u32>> {
        Ok(self.output_sample_rate().measured)
    }
}

fn stream_config(
    config: &AppBroadcastConfig,
    sample_rate: u32,
    mode: BroadcastBindMode,
) -> AppBroadcastConfig {
    let mut stream = config.with_sample_rate(sample_rate);
    let bind = stream.bind.ip();
    let ip = match (mode, bind) {
        (BroadcastBindMode::Loopback, _) if bind.is_loopback() => bind,
        (BroadcastBindMode::Lan, _) if !bind.is_loopback() => bind,
        (BroadcastBindMode::Loopback, IpAddr::V4(_)) => Ipv4Addr::LOCALHOST.into(),
        (BroadcastBindMode::Loopback, IpAddr::V6(_)) => Ipv6Addr::LOCALHOST.into(),
        (BroadcastBindMode::Lan, IpAddr::V4(_)) => Ipv4Addr::UNSPECIFIED.into(),
        (BroadcastBindMode::Lan, IpAddr::V6(_)) => Ipv6Addr::UNSPECIFIED.into(),
    };
    stream.bind.set_ip(ip);
    stream
}

impl Packager for Backend {
    type Config = AppBroadcastConfig;
    type Live = Stream;

    const IS_AVAILABLE: bool = true;

    fn is_live(live: &Stream) -> bool {
        live.handle.status().is_live
    }

    fn release(master: &mut MasterOutputsHandle) -> BroadcastResult<()> {
        master.clear_slot(MasterSlot::Broadcast);
        Ok(())
    }

    fn start(
        host: &AppHost,
        master: &mut MasterOutputsHandle,
        config: &AppBroadcastConfig,
        bind_mode: BroadcastBindMode,
    ) -> BroadcastResult<Option<Stream>> {
        let Some(sample_rate) = host.output_sample_rate().measured else {
            return Ok(None);
        };
        let config = stream_config(config, sample_rate, bind_mode);
        let (output, handle) = Broadcast::start(config)?;
        let output: Box<dyn LiveOutput> = Box::new(output);
        master.set_slot(host, MasterSlot::Broadcast, Some(output))?;
        Ok(Some(Stream { handle }))
    }

    fn stop(live: Stream) {
        live.handle.stop();
    }

    fn telemetry(live: &Stream) -> BroadcastTelemetry {
        let status = live.handle.status();
        BroadcastTelemetry {
            segments: status.segments,
            dropped_samples: status.dropped_samples,
            active_listeners: status.active_listeners,
            served_requests: status.served_requests,
            last_error: status.last_error.map(|error| error.to_string()),
        }
    }

    fn url(live: &Stream) -> &str {
        live.handle.url()
    }
}

#[cfg(test)]
fn start<H: BroadcastHost>(host: &H, config: AppBroadcastConfig) -> BroadcastResult<Stream> {
    let (output, handle) = Broadcast::start(config)?;
    let mut outputs = OutputGroup::new();
    outputs.push(output);
    host.enable_outputs(outputs)?;
    Ok(Stream { handle })
}

#[cfg(test)]
fn release<H: BroadcastHost>(host: &H) -> BroadcastResult<()> {
    host.disable_outputs()
}

#[cfg(test)]
fn measured_config<H: BroadcastHost>(
    host: &H,
    config: &AppBroadcastConfig,
) -> BroadcastResult<Option<AppBroadcastConfig>> {
    Ok(host
        .measured_sample_rate()?
        .map(|sample_rate| config.with_sample_rate(sample_rate)))
}

#[cfg(test)]
mod tests {
    use kithara::{
        platform::{
            CancelToken,
            sync::{
                Mutex,
                atomic::{AtomicU32, Ordering},
            },
            thread,
            time::{Duration, WallInstant},
        },
        worker::{Worker, WorkerConfig},
    };

    use super::*;
    use crate::{document::Document, pools};

    struct SampleRateSession {
        sample_rate: AtomicU32,
        outputs: Mutex<Option<OutputGroup>>,
    }

    impl SampleRateSession {
        fn new(sample_rate: u32) -> Self {
            Self {
                outputs: Mutex::new(None),
                sample_rate: AtomicU32::new(sample_rate),
            }
        }
    }

    impl BroadcastHost for SampleRateSession {
        fn disable_outputs(&self) -> BroadcastResult<()> {
            self.outputs.lock().take();
            Ok(())
        }

        fn enable_outputs(&self, outputs: OutputGroup) -> BroadcastResult<()> {
            *self.outputs.lock() = Some(outputs);
            Ok(())
        }

        fn measured_sample_rate(&self) -> BroadcastResult<Option<u32>> {
            let sample_rate = self.sample_rate.load(Ordering::Relaxed);
            Ok((sample_rate != 0).then_some(sample_rate))
        }
    }

    fn config(shutdown: &CancelToken) -> AppBroadcastConfig {
        AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("test pools"),
        )
        .cancel(shutdown.child())
        .build()
    }

    fn on_air(sample_rate: u32) -> (Stream, SampleRateSession, CancelToken) {
        let session = SampleRateSession::new(sample_rate);
        let shutdown = CancelToken::root();
        let config = measured_config(&session, &config(&shutdown))
            .expect("sample-rate query")
            .expect("a measured rate yields a config");
        let stream = start(&session, config).expect("the packager starts");
        (stream, session, shutdown)
    }

    #[kithara::test(native)]
    fn configuration_waits_for_the_measured_session_sample_rate() {
        let session = SampleRateSession::new(0);
        let shutdown = CancelToken::root();
        let configured = AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("test pools"),
        )
        .cancel(shutdown.child())
        .bit_rate(192_000)
        .build();

        assert!(measured_config(&session, &configured).unwrap().is_none());
        assert!(
            measured_config(&session, &configured).unwrap().is_none(),
            "an unmeasured rate is a retry, not a failure"
        );

        session.sample_rate.store(48_000, Ordering::Relaxed);
        let config = measured_config(&session, &configured)
            .unwrap()
            .expect("measured sample rate");

        assert_eq!(config.sample_rate, 48_000);
        assert_eq!(config.bit_rate, 192_000);
    }

    #[kithara::test(native)]
    fn starting_takes_the_output_group_and_stopping_gives_it_back() {
        let (stream, session, shutdown) = on_air(48_000);
        assert!(
            session.outputs.lock().is_some(),
            "the running stream holds the session's output group"
        );

        release(&session).expect("release output group");
        Backend::stop(stream);

        assert!(
            session.outputs.lock().is_none(),
            "the drained stream returns the output group"
        );
        shutdown.cancel();
    }

    #[kithara::test(native)]
    fn a_dropped_output_group_ends_the_stream() {
        let (stream, session, shutdown) = on_air(48_000);
        session.outputs.lock().take();

        let deadline = WallInstant::now() + Duration::from_secs(5);
        while Backend::is_live(&stream) {
            assert!(WallInstant::now() < deadline, "the broadcast did not drain");
            thread::paced_backoff(Duration::from_millis(1));
            thread::yield_now();
        }

        assert!(!Backend::is_live(&stream));
        shutdown.cancel();
    }

    #[kithara::test(native)]
    fn broadcast_tuning_reaches_the_stream_without_enabling_lan() {
        const RATE: u32 = 44_100;

        let document: Document = serde_yaml_ng::from_str(
            "broadcast:\n  bit_rate: 256000\n  window: 9\n  segment_target: 2s\n  bind: '192.0.2.1:8050'\n",
        )
        .expect("broadcast tuning");
        let shutdown = CancelToken::root();
        let mut config = AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("test pools"),
        )
        .cancel(shutdown.child())
        .channels(4)
        .build();

        config.apply(document.broadcast);

        let local = stream_config(&config, RATE, BroadcastBindMode::Loopback);
        assert!(local.bind.ip().is_loopback());
        assert_eq!(local.bind.port(), 8050);
        let shared = stream_config(&config, RATE, BroadcastBindMode::Lan);
        assert_eq!(shared.bind.to_string(), "192.0.2.1:8050");
        assert_eq!(shared.bit_rate, 256_000);
        assert_eq!(shared.window, 9);
        assert_eq!(shared.segment_target, Duration::from_secs(2));
        assert_eq!(shared.sample_rate, RATE);
        assert_eq!(shared.channels, 4);
    }
}
