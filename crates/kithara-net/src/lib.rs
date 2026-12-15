#![forbid(unsafe_code)]

mod backend;
mod client;
mod error;
mod metrics;
mod observe;
mod platform;
mod range_response;
mod resumable;
mod retry;
#[cfg(all(test, not(reqwest_backend)))]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod traits;
mod transport;
mod types;

#[cfg(all(any(test, feature = "mock"), not(target_arch = "wasm32")))]
pub mod mock {
    pub use crate::traits::NetMock;
}

/// The protocol between the `client-host` backend and the transport a host
/// application installs once per process.
#[cfg(feature = "client-host")]
pub mod host {
    pub use crate::backend::host::{
        AlreadyInstalled, HostBuffer, HostCall, HostEvents, HostFailure, HostMethod, HostRequest,
        HostRequestBody, HostTransport, install,
    };
}

pub use crate::{
    client::HttpClient,
    error::{NetError, NetResult, Retryability},
    observe::{NetObserver, Observer},
    range_response::ContentRange,
    traits::{ByteStream, HttpBody, Net},
    transport::HttpTransport,
    types::{
        Compression, CompressionAlgorithm, Headers, ImpersonatePreset, NetOptions, NetOptionsPatch,
        RangeSpec, RetryPolicy, RetryPolicyPatch,
    },
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
