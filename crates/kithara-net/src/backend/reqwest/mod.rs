#[cfg(wreq_backend)]
mod certificate;
#[cfg(wreq_backend)]
mod emulate;
mod error;
mod transport;
#[cfg(wreq_backend)]
mod wreq;

use platform::{BackendError, Client, RequestPolicy, build_client};
pub(crate) use transport::Transport;

#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
use native as platform;

#[cfg(target_arch = "wasm32")]
mod wasm;
#[cfg(target_arch = "wasm32")]
use wasm as platform;
