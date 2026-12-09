//! What the graphics device holds for this process.
//!
//! The renderer's own counters see only the resources it asked for; the bulk
//! of a frame's cost is the command-buffer storage the driver allocates
//! underneath them, which appears in no wgpu report. The device itself does
//! know, and answers in bytes — so a budget on the renderer is expressed
//! against [`allocated_bytes`], not against a resource count.
//!
//! Every backend that cannot answer returns `None`, which a caller reports as
//! "unmeasured" rather than as zero.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
mod portable;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use apple::allocated_bytes;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub use portable::allocated_bytes;
