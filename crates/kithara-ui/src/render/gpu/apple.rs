/// Bytes the process's graphics device currently holds, when the platform can
/// say.
///
/// `None` means this machine offers no Metal device at all.
#[must_use]
pub fn allocated_bytes() -> Option<u64> {
    kithara_apple::metal::allocated_bytes()
}
