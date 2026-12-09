/// Bytes the process's graphics device currently holds, when the platform can
/// say.
///
/// Always `None`: this build has no device to ask on a non-Apple target.
#[must_use]
pub fn allocated_bytes() -> Option<u64> {
    None
}
