#![forbid(unsafe_code)]

mod batch;
mod cmd;
mod config;
mod downloader;
mod event;
mod logging;
mod peer;
mod registry;
mod request;
mod response;
#[cfg(test)]
mod tests;

pub use cmd::{
    DemandFn, FetchCmd, OnCompleteFn, OnResponseFn, OnSlowFn, WriterFn, reject_html_response,
};
pub use config::{DownloaderConfig, DownloaderConfigPatch};
pub use downloader::Downloader;
pub use event::{CancelReason, DownloaderEvent, RequestId, RequestMethod, RequestPriority};
pub use logging::{RedactedNetError, RedactedUrl};
pub use peer::{FetchPeer, Peer, PeerHandle};
pub use response::{BodyStream, FetchResponse, InitialResponse, InitialResponseSlot};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
