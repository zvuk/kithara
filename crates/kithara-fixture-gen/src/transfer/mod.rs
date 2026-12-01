mod client;
mod types;
mod validate;

pub(crate) use client::{build_client, download};
pub(crate) use types::{Deadline, RedactedUrl, TransferError, TransferObserver, TransferRequest};
use validate::{
    ContentRange, TransferState, validate_initial_response, validate_resumed_response,
    validate_status,
};
