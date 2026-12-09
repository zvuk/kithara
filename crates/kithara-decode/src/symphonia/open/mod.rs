mod inner;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod mp4;
mod probe;

pub(crate) use inner::FileOpen;
