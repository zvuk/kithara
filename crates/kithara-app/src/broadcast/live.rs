use kithara::{
    broadcast::{Broadcast, BroadcastHandle},
    output::LiveOutput,
};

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

/// The running stream fed by the Host master-output slot.
pub(crate) struct Stream {
    handle: BroadcastHandle,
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
        let mut config = config.with_sample_rate(sample_rate);
        config.bind = bind_mode.socket_addr();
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
mod tests {
    use kithara::{
        host::HostConfig,
        platform::CancelToken,
        worker::{Worker, WorkerConfig},
    };

    use super::*;
    use crate::{document::Document, pools};

    fn host() -> AppHost {
        let pools = pools::build(&pools::PoolsSection::default()).expect("app pools");
        pools::host(HostConfig::offline(pools).build()).expect("test host")
    }

    #[kithara::test(native)]
    fn configuration_waits_for_the_measured_session_sample_rate() {
        let host = host();
        let mut master = MasterOutputsHandle::new();
        let shutdown = CancelToken::root();
        let configured = AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("test pools"),
        )
        .cancel(shutdown.child())
        .bit_rate(192_000)
        .build();

        assert!(
            Backend::start(&host, &mut master, &configured, BroadcastBindMode::Loopback)
                .unwrap()
                .is_none()
        );
        assert!(
            Backend::start(&host, &mut master, &configured, BroadcastBindMode::Lan)
                .unwrap()
                .is_none(),
            "an unmeasured rate is a retry, not a failure"
        );
        shutdown.cancel();
    }

    #[kithara::test(native)]
    fn releasing_the_broadcast_slot_succeeds_when_idle() {
        let mut master = MasterOutputsHandle::new();
        Backend::release(&mut master).expect("release broadcast slot");
    }

    /// A document that names `broadcast: {bit_rate: ...}` must parse under
    /// the real configuration document schema, and the patch it carries must
    /// reach a `BroadcastConfig` without disturbing fields the document left
    /// unnamed.
    #[kithara::test(native)]
    fn the_broadcast_section_parses_and_reaches_the_config() {
        let document: Document = serde_yaml_ng::from_str("broadcast:\n  bit_rate: 256000\n")
            .expect("the document types");
        let shutdown = CancelToken::root();
        let mut config = AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            pools::build(&pools::PoolsSection::default()).expect("test pools"),
        )
        .cancel(shutdown.child())
        .channels(4)
        .build();

        config.apply(document.broadcast);

        assert_eq!(config.bit_rate, 256_000);
        assert_eq!(
            config.channels, 4,
            "a document naming only bit_rate must not reset the seeded channel count"
        );
        shutdown.cancel();
    }
}
