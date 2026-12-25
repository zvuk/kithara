mod dispatch;
mod mechanism;
#[cfg(any(test, feature = "routes"))]
pub(crate) mod runners;
mod stateful;
pub(crate) mod table;
#[cfg(test)]
mod tests;

pub(crate) use mechanism::{Route, dispatch_simd, route, simd_native, simd_target};
