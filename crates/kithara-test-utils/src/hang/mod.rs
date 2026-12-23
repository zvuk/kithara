/// The watchdog is off under Miri and when the feature is off. It measures real
/// seconds and aborts the process, while Miri runs far slower than native.
/// It would only report the interpreter and kill the test binary.
#[cfg(all(feature = "hang", not(miri)))]
pub(crate) mod real;
#[cfg(all(feature = "hang", not(miri)))]
pub use real::*;

#[cfg(any(not(feature = "hang"), miri))]
mod noop;
#[cfg(any(not(feature = "hang"), miri))]
pub use noop::*;

#[cfg(not(target_arch = "wasm32"))]
mod diagnostic;
mod lifecycle;
mod soft_fail;

#[doc(hidden)]
pub use lifecycle::{TestLifecycle, TestPhase, TestPhaseObserver};
pub use soft_fail::{soft_fail_matches, soft_fail_tolerates};
