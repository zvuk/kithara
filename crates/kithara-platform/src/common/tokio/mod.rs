pub(crate) mod async_lock;
#[cfg(any(feature = "flash", target_arch = "wasm32"))]
pub(crate) mod oncecell;
