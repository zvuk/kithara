mod core;
#[cfg(not(all(target_os = "macos", feature = "system-log")))]
mod file;
#[cfg(all(target_os = "macos", feature = "system-log"))]
mod unified;

pub use self::core::{DEFAULT_LOG_FILE, init_tracing};
#[cfg(not(all(target_os = "macos", feature = "system-log")))]
use self::file::subscriber;
#[cfg(all(target_os = "macos", feature = "system-log"))]
use self::unified::subscriber;
