#[cfg(any(test, not(any(target_os = "macos", target_os = "ios"))))]
mod dft;
pub(in crate::backend) mod kernels;
#[cfg(test)]
mod tests;

#[cfg(any(test, not(any(target_os = "macos", target_os = "ios"))))]
pub(crate) use dft::{Dft, Work};
