use objc2::{msg_send, rc::Retained, runtime::AnyObject};

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    /// The process's default Metal device, retained, or null on a machine that
    /// offers none.
    fn MTLCreateSystemDefaultDevice() -> *mut AnyObject;
}

/// Bytes the process's Metal device currently holds.
///
/// `None` on a machine that offers no Metal device at all, which a caller
/// reports as unmeasured rather than as zero.
#[must_use]
pub fn allocated_bytes() -> Option<u64> {
    // SAFETY: MTLCreateSystemDefaultDevice returns null or a caller-owned MTLDevice,
    // retained/released by Retained::from_raw. Its currentAllocatedSize property
    // returns NSUInteger, read here as usize.
    unsafe {
        let device = Retained::from_raw(MTLCreateSystemDefaultDevice())?;
        let bytes: usize = msg_send![&*device, currentAllocatedSize];
        Some(bytes as u64)
    }
}
