mod client;
mod types;
mod validate;

pub(crate) use client::{TransferClient, build_client, download};
pub(crate) use types::{
    Deadline, RedactedUrl, ResumePolicy, TransferError, TransferObserver, TransferRequest,
};
use validate::{
    ResumedResponse, TransferState, validate_initial_response, validate_resumed_response,
    validate_status,
};
