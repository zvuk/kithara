use std::io::{self, ErrorKind, Read};

use kithara_platform::time::Duration;
use reqwest::{
    blocking::{Client, Response},
    header::{HeaderValue, IF_RANGE, RANGE},
    redirect::Policy,
};
use url::Url;

use super::{
    RedactedUrl, TransferError, TransferObserver, TransferRequest, TransferState,
    validate_initial_response, validate_resumed_response, validate_status,
};

const READ_CHUNK_BYTES: usize = 16 * 1024;

struct NoopObserver;
impl TransferObserver for NoopObserver {}

struct BodyRead {
    eof_clean: bool,
    io_error: Option<io::Error>,
    read_this_response: u64,
}

pub(crate) fn build_client(
    url: &Url,
    stall: Duration,
    allow_redirects: bool,
) -> Result<Client, TransferError> {
    let mut builder = Client::builder().timeout(stall);
    if !allow_redirects {
        builder = builder.redirect(Policy::none());
    }
    builder.build().map_err(|source| TransferError::Request {
        url: RedactedUrl::new(url),
        source: source.without_url(),
    })
}

fn read_body_chunked(
    response: &mut Response,
    state: &mut TransferState,
    req: &TransferRequest<'_>,
    expected_response_len: Option<u64>,
) -> Result<BodyRead, TransferError> {
    let noop = NoopObserver;
    let observer = req.observer.unwrap_or(&noop);
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    let mut read_this_response = 0_u64;
    loop {
        match response.read(&mut chunk) {
            Ok(0) => {
                return Ok(BodyRead {
                    eof_clean: true,
                    io_error: None,
                    read_this_response,
                });
            }
            Ok(n) => {
                let n_u64 = n as u64;
                read_this_response += n_u64;
                let exceeds_part =
                    expected_response_len.is_some_and(|len| read_this_response > len);
                let exceeds_total = state
                    .expected_total
                    .is_some_and(|total| (state.bytes.len() as u64) + n_u64 > total);
                if exceeds_part || exceeds_total {
                    return Err(TransferError::Changed {
                        url: RedactedUrl::new(req.url),
                        reason: "response body exceeded declared byte length".to_owned(),
                    });
                }
                state.bytes.extend_from_slice(&chunk[..n]);
                req.deadline.remaining(req.url).inspect_err(|_| {
                    observer.on_budget_expired(state.requests_started, state.bytes.len() as u64);
                })?;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                return Ok(BodyRead {
                    eof_clean: false,
                    io_error: Some(error),
                    read_this_response,
                });
            }
        }
    }
}

fn send_request(
    req: &TransferRequest<'_>,
    state: &mut TransferState,
    offset: u64,
) -> Result<Option<Response>, TransferError> {
    let noop = NoopObserver;
    let observer = req.observer.unwrap_or(&noop);
    let remaining = req.deadline.remaining(req.url).inspect_err(|_| {
        observer.on_budget_expired(state.requests_started, offset);
    })?;
    state.requests_started += 1;
    observer.on_request(state.requests_started, offset, remaining);

    let mut request = req.client.get(req.url.clone()).headers(req.headers.clone());
    // Set an explicit per-request deadline only once remaining budget drops
    // below `stall`; otherwise keep reqwest's blocking client timeout as a
    // pure per-read idle stall bound so healthy slow streams finish cleanly.
    if remaining < req.stall {
        request = request.timeout(remaining);
    }
    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
        if let Some(validator) = state.if_range_value()
            && let Ok(header) = HeaderValue::from_str(validator)
        {
            request = request.header(IF_RANGE, header);
        }
    }

    let response = match request.send() {
        Ok(response) => response,
        Err(source) if source.is_timeout() => {
            observer.on_response_timeout(state.requests_started, offset);
            return Ok(None);
        }
        Err(source) => {
            return Err(TransferError::Request {
                url: RedactedUrl::new(req.url),
                source: source.without_url(),
            });
        }
    };
    observer.on_response_status(state.requests_started, offset, response.status());
    validate_status(&response, req.url, req.refresh)?;
    Ok(Some(response))
}

pub(crate) fn download(req: &TransferRequest<'_>) -> Result<(Vec<u8>, u64), TransferError> {
    let noop = NoopObserver;
    let observer = req.observer.unwrap_or(&noop);
    let mut state = TransferState::default();
    download_loop(req, observer, &mut state).inspect_err(|_| {
        observer.on_failure(state.requests_started, state.bytes.len());
    })
}

fn download_loop(
    req: &TransferRequest<'_>,
    observer: &dyn TransferObserver,
    state: &mut TransferState,
) -> Result<(Vec<u8>, u64), TransferError> {
    loop {
        let offset = if req.resumable {
            state.bytes.len() as u64
        } else {
            0
        };
        let Some(mut response) = send_request(req, state, offset)? else {
            continue;
        };
        let expected_part = if offset == 0 {
            validate_initial_response(state, &response, req.url)?
        } else {
            validate_resumed_response(state, &response, req.url, offset)?
        };
        let body = read_body_chunked(&mut response, state, req, expected_part)?;
        let reached_total = state
            .expected_total
            .map_or(body.eof_clean, |total| (state.bytes.len() as u64) == total);
        let complete = body.eof_clean && reached_total;
        observer.on_body(state.requests_started, offset, state.bytes.len(), complete);

        if reached_total {
            return Ok((std::mem::take(&mut state.bytes), state.requests_started));
        }
        if req.resumable {
            if body.eof_clean && body.read_this_response == 0 {
                return Err(TransferError::Truncated {
                    url: RedactedUrl::new(req.url),
                    expected: state.expected_total.unwrap_or(0),
                    received: state.bytes.len() as u64,
                });
            }
            continue;
        }
        if body
            .io_error
            .as_ref()
            .is_some_and(|error| error.kind() == ErrorKind::TimedOut)
        {
            state.reset_body();
            continue;
        }
        return match body.io_error {
            Some(source) => Err(TransferError::Body {
                url: RedactedUrl::new(req.url),
                source,
            }),
            None => Err(TransferError::Truncated {
                url: RedactedUrl::new(req.url),
                expected: state.expected_total.unwrap_or(0),
                received: state.bytes.len() as u64,
            }),
        };
    }
}
