use std::{fs::OpenOptions, path::Path, sync::Mutex};

use tracing::Dispatch;
use tracing_subscriber::EnvFilter;

use super::DEFAULT_LOG_FILE;

/// Writes to `KITHARA_LOG_FILE`, or [`DEFAULT_LOG_FILE`] in the working
/// directory.
pub(super) fn subscriber(filter: EnvFilter) -> Dispatch {
    let path = std::env::var_os("KITHARA_LOG_FILE").unwrap_or_else(|| DEFAULT_LOG_FILE.into());
    file_subscriber(filter, Path::new(&path))
}

fn file_subscriber(filter: EnvFilter, path: &Path) -> Dispatch {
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native, platform = [default, apple])]
    fn file_logging_retains_fields_and_filtering() {
        let dir = kithara_test_utils::TestTempDir::new();
        let path = dir.path().join("app.log");
        let dispatch = file_subscriber(EnvFilter::new("info"), &path);
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::debug!("filtered logging probe");
            tracing::info!(status = 503_u16, "file logging probe");
        });
        drop(dispatch);
        let text = std::fs::read_to_string(path).expect("the file destination is readable");
        assert!(text.contains("file logging probe") && text.contains("status=503"));
        assert!(!text.contains("filtered logging probe"));
    }
}
