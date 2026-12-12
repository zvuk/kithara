#![forbid(unsafe_code)]

mod cipher;
mod context;
mod decrypt;
mod error;
mod registry;

#[cfg(test)]
mod tests;

pub use cipher::UniqueBinaryCipher;
pub use context::DecryptContext;
pub use decrypt::aes128_cbc_process_chunk;
pub use error::DrmError;
pub use registry::{
    KeyProcessResult, KeyProcessor, KeyProcessorRegistry, KeyRequest, KeyRequestFactory,
    KeyRequestResolver, PreparedKeyRequest,
};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
