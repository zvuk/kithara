#[cfg(target_arch = "wasm32")]
mod browser_output;
#[cfg(not(target_arch = "wasm32"))]
mod clock_measurement;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod threads;
#[cfg(any(not(target_arch = "wasm32"), feature = "subscriber"))]
mod tracing_init;
#[cfg(not(target_arch = "wasm32"))]
pub mod usdt;
#[cfg(not(target_arch = "wasm32"))]
mod wall;

#[cfg(target_arch = "wasm32")]
pub use browser_output::OutputStartupProbe;
#[cfg(not(target_arch = "wasm32"))]
pub use clock_measurement::ClockMeasurement;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use threads::native_thread_count;
#[cfg(any(not(target_arch = "wasm32"), feature = "subscriber"))]
pub use tracing_init::{init_tracing, setup_tracing, setup_tracing_with_filter};
#[cfg(not(target_arch = "wasm32"))]
pub use wall::wall_sleep;
