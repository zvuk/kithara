pub(crate) use state::{ComposedDecoder, DecoderRuntime};
use state::{HeadStrip, PcmOriginState, Prefill};

mod decode;
mod decoder;
mod presentation;
mod state;
mod trim;
#[cfg(feature = "symphonia")]
mod typed;
#[cfg(feature = "symphonia")]
pub use typed::TypedStream;

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod tests;
