mod core;
#[cfg(all(
    feature = "keystore",
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
mod dbus;
#[cfg(not(any(feature = "keystore", target_arch = "wasm32")))]
mod file;
#[cfg(all(feature = "keystore", target_os = "macos"))]
mod keychain;
#[cfg(all(
    any(feature = "keystore", target_arch = "wasm32"),
    not(all(
        feature = "keystore",
        any(target_os = "macos", target_os = "windows", unix),
        not(any(target_os = "ios", target_os = "android"))
    ))
))]
mod unsupported;
#[cfg(all(feature = "keystore", target_os = "windows"))]
mod windows;

use self::core::Opened;
pub use self::core::{SecretError, Secrets};
#[cfg(all(
    feature = "keystore",
    unix,
    not(any(target_os = "macos", target_os = "ios", target_os = "android"))
))]
use self::dbus::store;
#[cfg(not(any(feature = "keystore", target_arch = "wasm32")))]
use self::file::store;
#[cfg(all(feature = "keystore", target_os = "macos"))]
use self::keychain::store;
#[cfg(all(
    any(feature = "keystore", target_arch = "wasm32"),
    not(all(
        feature = "keystore",
        any(target_os = "macos", target_os = "windows", unix),
        not(any(target_os = "ios", target_os = "android"))
    ))
))]
use self::unsupported::store;
#[cfg(all(feature = "keystore", target_os = "windows"))]
use self::windows::store;
