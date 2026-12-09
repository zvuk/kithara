pub(crate) use state::{ComposedDecoder, DecoderRuntime};
use state::{HeadStrip, PcmOriginState, Prefill};

mod decoder;
mod presentation;
mod state;
mod trim;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod tests;
