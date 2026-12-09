use tracing::metadata::LevelFilter;
use tracing_subscriber::{EnvFilter, util::SubscriberInitExt};

use super::subscriber;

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

    subscriber(filter).try_init()?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        system_log = cfg!(all(target_os = "macos", feature = "system-log")),
        "application logging initialized"
    );
    Ok(())
}
