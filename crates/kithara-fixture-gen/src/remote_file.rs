use std::io::Write as _;

use kithara_platform::time::{Duration, SystemTime};
use reqwest::{StatusCode, header::HeaderMap};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;

use crate::{
    hls_hydrate::HydrateError,
    transfer::{
        Deadline, RedactedUrl, ResumePolicy, TransferError, TransferObserver, TransferRequest,
        build_client, download,
    },
};

#[derive(Debug, Error)]
pub(crate) enum RemoteFileError {
    #[error(transparent)]
    Fetch(#[from] HydrateError),
    #[error("invalid remote fixture URL")]
    Url(#[from] url::ParseError),
    #[error("{url}: expected {expected} bytes, received {received}")]
    Length {
        url: RedactedUrl,
        expected: u64,
        received: u64,
    },
    #[error("{url}: answered {status} instead of resuming at byte {offset}")]
    Resume {
        url: RedactedUrl,
        offset: u64,
        status: StatusCode,
    },
    #[error("{url}: SHA-256 mismatch, expected {expected}, received {received}")]
    Digest {
        url: RedactedUrl,
        expected: String,
        received: String,
    },
}

struct FetchDiagnostics<'a> {
    url: &'a Url,
}

impl TransferObserver for FetchDiagnostics<'_> {
    fn on_budget_expired(&self, requests_started: u64, retained_bytes: u64) {
        diagnostic(
            self.url,
            "budget_expired",
            format_args!("requests_started={requests_started} retained_bytes={retained_bytes}"),
        );
    }

    fn on_request(&self, sequence: u64, offset: u64, remaining: Duration) {
        diagnostic(
            self.url,
            "request",
            format_args!(
                "request_sequence={sequence} offset={offset} remaining_ms={}",
                remaining.as_millis()
            ),
        );
    }

    fn on_response_timeout(&self, sequence: u64, offset: u64) {
        diagnostic(
            self.url,
            "response",
            format_args!("request_sequence={sequence} offset={offset} outcome=timeout"),
        );
    }

    fn on_response_status(&self, sequence: u64, offset: u64, status: StatusCode) {
        diagnostic(
            self.url,
            "response",
            format_args!(
                "request_sequence={sequence} offset={offset} status={}",
                status.as_u16()
            ),
        );
    }

    fn on_body(&self, sequence: u64, offset: u64, retained_bytes: usize, complete: bool) {
        diagnostic(
            self.url,
            "body",
            format_args!(
                "request_sequence={sequence} offset={offset} retained_bytes={retained_bytes} complete={complete}"
            ),
        );
    }

    fn on_failure(&self, requests_started: u64, retained_bytes: usize) {
        diagnostic(
            self.url,
            "complete",
            format_args!(
                "outcome=request_error requests_started={requests_started} retained_bytes={retained_bytes}"
            ),
        );
    }
}

/// Downloads one public file and verifies its size and SHA-256 digest.
pub(crate) fn fetch_verified(
    url: &Url,
    sha256_hex: &str,
    length: u64,
    timeout: Duration,
    stall: Duration,
) -> Result<Vec<u8>, RemoteFileError> {
    let client = build_client(url, stall, true).map_err(|err| {
        diagnostic(
            url,
            "complete",
            format_args!("outcome=client_error requests_started=0 retained_bytes=0"),
        );
        HydrateError::from(err)
    })?;
    let deadline = Deadline::new(timeout);
    diagnostic(
        url,
        "budget_start",
        format_args!(
            "deadline={deadline:?} timeout_ms={} stall_ms={}",
            timeout.as_millis(),
            stall.as_millis()
        ),
    );
    let headers = HeaderMap::new();
    let observer = FetchDiagnostics { url };
    let request = TransferRequest {
        client: &client,
        deadline,
        headers: &headers,
        observer: Some(&observer),
        refresh: &[],
        resume: ResumePolicy::Verified,
        url,
    };
    let (bytes, requests_started) = match download(&request) {
        Ok(result) => result,
        Err(TransferError::Resume {
            url,
            offset,
            status,
        }) => {
            return Err(RemoteFileError::Resume {
                url,
                offset,
                status,
            });
        }
        Err(error) => return Err(HydrateError::from(error).into()),
    };
    let received = bytes.len() as u64;
    if received != length {
        diagnostic(
            url,
            "complete",
            format_args!(
                "outcome=length_error requests_started={requests_started} retained_bytes={received}"
            ),
        );
        return Err(RemoteFileError::Length {
            url: RedactedUrl::new(url),
            expected: length,
            received,
        });
    }
    let digest = hex::encode(Sha256::digest(&bytes));
    if digest != sha256_hex {
        diagnostic(
            url,
            "complete",
            format_args!(
                "outcome=digest_error requests_started={requests_started} retained_bytes={received}"
            ),
        );
        return Err(RemoteFileError::Digest {
            url: RedactedUrl::new(url),
            expected: sha256_hex.to_owned(),
            received: digest,
        });
    }
    diagnostic(
        url,
        "complete",
        format_args!(
            "outcome=verified requests_started={requests_started} retained_bytes={received}"
        ),
    );
    Ok(bytes)
}

/// Writes a diagnostic line; output write failures do not alter fixture results.
fn diagnostic(url: &Url, phase: &str, fields: std::fmt::Arguments<'_>) {
    drop(writeln!(
        std::io::stdout().lock(),
        "cargo:warning=fixture_fetch pid={} at={:?} url={} phase={phase} {fields}",
        std::process::id(),
        SystemTime::now(),
        RedactedUrl::new(url)
    ));
}
