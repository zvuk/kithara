mod inner;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod mp4;
mod probe;

pub(crate) use inner::FileOpen;
