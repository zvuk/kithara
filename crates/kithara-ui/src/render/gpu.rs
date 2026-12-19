/// Bytes the process's graphics device holds now, when the platform can
/// report it.
///
/// `None` means this build has no device to ask - a non-Apple target today,
/// or a machine that offers no Metal device at all.
#[must_use]
pub fn allocated_bytes() -> Option<u64> {
    platform::allocated_bytes()
}

mod platform {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub(super) fn allocated_bytes() -> Option<u64> {
        kithara_apple::metal::allocated_bytes()
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    pub(super) fn allocated_bytes() -> Option<u64> {
        None
    }
}
