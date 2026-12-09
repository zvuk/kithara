use tracing::Dispatch;
use tracing_oslog::OsLogger;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

/// Writes to macOS Unified Logging under the application's subsystem.
pub(super) fn subscriber(filter: EnvFilter) -> Dispatch {
    Dispatch::new(
        tracing_subscriber::registry()
            .with(filter)
            .with(OsLogger::new("com.kithara.app", "runtime")),
    )
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native, platform = apple)]
    fn packaged_logging_uses_unified_logging() {
        let dispatch = subscriber(EnvFilter::new("info"));
        assert!(dispatch.downcast_ref::<OsLogger>().is_some());
        tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::info_span!("packaged_logging_probe");
            let _entered = span.enter();
            tracing::info!(status = 503_u16, "kithara unified logging owner probe");
        });
    }
}
