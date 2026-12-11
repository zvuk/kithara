use tracing::metadata::LevelFilter;
use tracing_subscriber::{EnvFilter, util::SubscriberInitExt};

/// Default file destination; `KITHARA_LOG_FILE` overrides it in file builds.
pub const DEFAULT_LOG_FILE: &str = "app.log";

/// Initialize tracing subscriber for the application.
///
/// Filter precedence: `RUST_LOG` env if set, otherwise the `directives`
/// passed in. macOS `system-log` builds use Unified Logging; other builds use
/// `KITHARA_LOG_FILE` or [`DEFAULT_LOG_FILE`] in the working directory.
///
/// # Errors
/// Returns an error if a directive is invalid or a subscriber is already installed.
pub fn init_tracing(directives: &[&str]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let filter = if let Ok(env_filter) = EnvFilter::try_from_default_env() {
        env_filter
    } else {
        let mut filter = EnvFilter::default();
        for directive in directives {
            filter = filter.add_directive((*directive).parse()?);
        }
        let has_global_level = directives.iter().any(|directive| !directive.contains('='));
        if !has_global_level {
            filter = filter.add_directive(LevelFilter::WARN.into());
        }
        filter
    };

    platform::subscriber(filter).try_init()?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        system_log = cfg!(all(target_os = "macos", feature = "system-log")),
        "application logging initialized"
    );
    Ok(())
}

/// Unified Logging: the packaged build writes through the operating system's
/// own log store.
#[cfg(all(target_os = "macos", feature = "system-log"))]
mod platform {
    use tracing::Dispatch;
    use tracing_oslog::OsLogger;
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

    pub(super) fn subscriber(filter: EnvFilter) -> Dispatch {
        Dispatch::new(
            tracing_subscriber::registry()
                .with(filter)
                .with(OsLogger::new("com.kithara.app", "runtime")),
        )
    }
}

/// A file in the working directory, or `KITHARA_LOG_FILE` when it names one.
#[cfg(not(all(target_os = "macos", feature = "system-log")))]
mod platform {
    use std::{fs::OpenOptions, path::Path, sync::Mutex};

    use tracing::Dispatch;
    use tracing_subscriber::EnvFilter;

    pub(super) fn subscriber(filter: EnvFilter) -> Dispatch {
        let path =
            std::env::var_os("KITHARA_LOG_FILE").unwrap_or_else(|| super::DEFAULT_LOG_FILE.into());
        file_subscriber(filter, Path::new(&path))
    }

    pub(super) fn file_subscriber(filter: EnvFilter, path: &Path) -> Dispatch {
        let builder = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_line_number(false)
            .with_file(false);

        if let Ok(file) = OpenOptions::new().create(true).append(true).open(path) {
            Dispatch::new(
                builder
                    .with_writer(Mutex::new(file))
                    .with_ansi(false)
                    .finish(),
            )
        } else {
            Dispatch::new(builder.finish())
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[cfg(not(all(target_os = "macos", feature = "system-log")))]
    #[kithara::test(native, platform = [default, apple])]
    fn file_logging_retains_fields_and_filtering() {
        let dir = kithara_test_utils::TestTempDir::new();
        let path = dir.path().join("app.log");
        let dispatch = platform::file_subscriber(EnvFilter::new("info"), &path);
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::debug!("filtered logging probe");
            tracing::info!(status = 503_u16, "file logging probe");
        });
        drop(dispatch);
        let text = std::fs::read_to_string(path).expect("the file destination is readable");
        assert!(text.contains("file logging probe") && text.contains("status=503"));
        assert!(!text.contains("filtered logging probe"));
    }

    #[cfg(all(target_os = "macos", feature = "system-log"))]
    #[kithara::test(native, platform = apple)]
    fn packaged_logging_uses_unified_logging() {
        let dispatch = platform::subscriber(EnvFilter::new("info"));
        assert!(dispatch.downcast_ref::<tracing_oslog::OsLogger>().is_some());
        tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::info_span!("packaged_logging_probe");
            let _entered = span.enter();
            tracing::info!(status = 503_u16, "kithara unified logging owner probe");
        });
    }
}
