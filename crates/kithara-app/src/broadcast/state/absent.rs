use super::{BroadcastResult, BroadcastTelemetry, Packager, fixture::Stream};
use crate::{broadcast::BroadcastBindMode, master_outputs::MasterOutputsHandle, pools::AppHost};

pub(super) struct Absent;

impl Packager for Absent {
    type Config = ();
    type Live = Stream;

    const IS_AVAILABLE: bool = false;

    fn is_live(_live: &Stream) -> bool {
        true
    }

    fn release(_master: &mut MasterOutputsHandle) -> BroadcastResult<()> {
        Ok(())
    }

    fn start(
        _host: &AppHost,
        _master: &mut MasterOutputsHandle,
        _config: &(),
        _bind_mode: BroadcastBindMode,
    ) -> BroadcastResult<Option<Stream>> {
        Err("no packager in this build".into())
    }

    fn stop(_live: Stream) {}

    fn telemetry(_live: &Stream) -> BroadcastTelemetry {
        BroadcastTelemetry::default()
    }

    fn url(live: &Stream) -> &str {
        &live.0
    }
}
