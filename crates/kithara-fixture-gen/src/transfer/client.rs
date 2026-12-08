use std::{
    io, mem,
    sync::mpsc,
    thread::{self, JoinHandle},
};

use kithara_platform::{
    sync::{Arc, Notify},
    time::Duration,
    tokio::{
        runtime::{Builder, Handle},
        task,
    },
};
use reqwest::{
    Client, Error, Response, StatusCode,
    header::{HeaderMap, HeaderValue, IF_RANGE, RANGE},
    redirect::Policy,
};
use url::Url;

use super::{
    Deadline, RedactedUrl, ResumePolicy, ResumedResponse, TransferError, TransferObserver,
    TransferRequest, TransferState, validate_initial_response, validate_resumed_response,
    validate_status,
};

struct NoopObserver;
impl TransferObserver for NoopObserver {}

pub(crate) struct TransferClient {
    client: Client,
    handle: Handle,
    stop: Arc<Notify>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for TransferClient {
    fn drop(&mut self) {
        self.stop.notify_one();
        if let Some(thread) = self.thread.take() {
            drop(thread.join());
        }
    }
}

struct AttemptParams {
    client: Client,
    deadline: Deadline,
    headers: HeaderMap,
    offset: u64,
    policy: ResumePolicy,
    refresh: &'static [&'static str],
    url: Url,
    validator: Option<HeaderValue>,
}

enum AttemptOutcome {
    Body {
        status: StatusCode,
        eof_clean: bool,
        read_this_response: u64,
        body_error: Option<Error>,
    },
    ResponseTimeout,
    Restart {
        status: StatusCode,
    },
    BudgetExpired {
        status: Option<StatusCode>,
    },
    Fatal {
        status: Option<StatusCode>,
        error: TransferError,
    },
}

struct BodyChunkResult {
    body_error: Option<Error>,
    eof_clean: bool,
    read_this_response: u64,
}

enum ChunkRead {
    Done(BodyChunkResult),
    BudgetExpired,
    Fatal(TransferError),
}

/// Builds an HTTP client bound to a dedicated single-thread runtime enforcing
/// per-read idle timeouts (`stall`) independently from total transfer deadlines.
pub(crate) fn build_client(
    url: &Url,
    stall: Duration,
    allow_redirects: bool,
) -> Result<TransferClient, TransferError> {
    let mut builder = Client::builder()
        .connect_timeout(stall)
        .read_timeout(stall)
        .referer(false);
    if !allow_redirects {
        builder = builder.redirect(Policy::none());
    }
    let client = builder.build().map_err(|source| TransferError::Request {
        url: RedactedUrl::new(url),
        source: source.without_url(),
    })?;
    let stop = Arc::new(Notify::default());
    let stop_worker = Arc::clone(&stop);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<Handle>>(1);
    let thread = thread::Builder::new()
        .name("fixture-http".to_owned())
        .spawn(
            move || match Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => {
                    let handle = runtime.handle().clone();
                    drop(ready_tx.send(Ok(handle)));
                    runtime.block_on(stop_worker.notified());
                    runtime.shutdown_background();
                }
                Err(error) => drop(ready_tx.send(Err(error))),
            },
        )
        .map_err(|source| TransferError::Body {
            url: RedactedUrl::new(url),
            source,
        })?;
    let handle = ready_rx
        .recv()
        .map_err(|source| TransferError::Body {
            url: RedactedUrl::new(url),
            source: io::Error::other(source),
        })?
        .map_err(|source| TransferError::Body {
            url: RedactedUrl::new(url),
            source,
        })?;
    Ok(TransferClient {
        client,
        handle,
        stop,
        thread: Some(thread),
    })
}

async fn read_body_chunks(
    response: &mut Response,
    state: &mut TransferState,
    url: &Url,
    deadline: Deadline,
    expected_part: Option<u64>,
) -> ChunkRead {
    let mut read_this_response = 0_u64;
    loop {
        let next = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                return ChunkRead::Done(BodyChunkResult {
                    read_this_response,
                    body_error: None,
                    eof_clean: true,
                });
            }
            Err(error) => {
                return ChunkRead::Done(BodyChunkResult {
                    body_error: Some(error),
                    eof_clean: false,
                    read_this_response,
                });
            }
        };
        let len_u64 = next.len() as u64;
        read_this_response += len_u64;
        let exceeds_part = expected_part.is_some_and(|len| read_this_response > len);
        let exceeds_total = state
            .expected_total
            .is_some_and(|total| (state.bytes.len() as u64) + len_u64 > total);
        if exceeds_part || exceeds_total {
            return ChunkRead::Fatal(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: "response body exceeded declared byte length".to_owned(),
            });
        }
        state.bytes.extend_from_slice(&next);
        if deadline.remaining(url).is_err() {
            return ChunkRead::BudgetExpired;
        }
    }
}

async fn send_attempt(
    params: &AttemptParams,
    started_tx: &mpsc::SyncSender<Option<Duration>>,
) -> Result<Response, AttemptOutcome> {
    let Ok(remaining) = params.deadline.remaining(&params.url) else {
        let _ = started_tx.send(None);
        return Err(AttemptOutcome::BudgetExpired { status: None });
    };
    let mut request = params
        .client
        .get(params.url.clone())
        .headers(params.headers.clone())
        .timeout(remaining);
    if params.offset > 0 {
        request = request.header(RANGE, format!("bytes={}-", params.offset));
        if let Some(value) = &params.validator {
            request = request.header(IF_RANGE, value.clone());
        }
    }
    let _ = started_tx.send(Some(remaining));
    request.send().await.map_err(|source| {
        if source.is_timeout() {
            AttemptOutcome::ResponseTimeout
        } else {
            AttemptOutcome::Fatal {
                status: None,
                error: TransferError::Request {
                    url: RedactedUrl::new(&params.url),
                    source: source.without_url(),
                },
            }
        }
    })
}

fn prepare_attempt_response(
    params: &AttemptParams,
    state: &mut TransferState,
    response: &Response,
) -> Result<Option<u64>, AttemptOutcome> {
    let status = response.status();
    validate_status(response, &params.url, params.refresh).map_err(|error| {
        AttemptOutcome::Fatal {
            status: Some(status),
            error,
        }
    })?;
    if params.offset == 0 {
        return validate_initial_response(state, response, &params.url).map_err(|error| {
            AttemptOutcome::Fatal {
                status: Some(status),
                error,
            }
        });
    }
    match validate_resumed_response(state, response, &params.url, params.offset, params.policy) {
        Ok(ResumedResponse::Expected(expected)) => Ok(expected),
        Ok(ResumedResponse::RestartFromZero) => Err(AttemptOutcome::Restart { status }),
        Err(error) => Err(AttemptOutcome::Fatal {
            status: Some(status),
            error,
        }),
    }
}

async fn run_attempt(
    params: &AttemptParams,
    mut state: TransferState,
    started_tx: mpsc::SyncSender<Option<Duration>>,
) -> (TransferState, AttemptOutcome) {
    let mut response = match send_attempt(params, &started_tx).await {
        Ok(response) => response,
        Err(outcome) => return (state, outcome),
    };
    let status = response.status();
    let expected_part = match prepare_attempt_response(params, &mut state, &response) {
        Ok(expected) => expected,
        Err(outcome) => return (state, outcome),
    };
    let outcome = match read_body_chunks(
        &mut response,
        &mut state,
        &params.url,
        params.deadline,
        expected_part,
    )
    .await
    {
        ChunkRead::Done(body) => AttemptOutcome::Body {
            status,
            eof_clean: body.eof_clean,
            read_this_response: body.read_this_response,
            body_error: body.body_error,
        },
        ChunkRead::BudgetExpired => AttemptOutcome::BudgetExpired {
            status: Some(status),
        },
        ChunkRead::Fatal(_)
            if params.policy == ResumePolicy::Validated
                && params.offset > 0
                && status == StatusCode::PARTIAL_CONTENT =>
        {
            state.reset_body();
            AttemptOutcome::Restart { status }
        }
        ChunkRead::Fatal(error) => AttemptOutcome::Fatal {
            status: Some(status),
            error,
        },
    };
    (state, outcome)
}

fn execute_attempt(
    req: &TransferRequest<'_>,
    observer: &dyn TransferObserver,
    state: &mut TransferState,
    offset: u64,
) -> Result<AttemptOutcome, TransferError> {
    let params = AttemptParams {
        client: req.client.client.clone(),
        deadline: req.deadline,
        headers: req.headers.clone(),
        offset,
        policy: req.resume,
        refresh: req.refresh,
        url: req.url.clone(),
        validator: state.if_range_value(req.resume),
    };
    let prior_requests = state.requests_started;
    let moved_state = mem::take(state);
    state.requests_started = prior_requests;
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    drop(task::spawn_on(&req.client.handle, async move {
        let res = run_attempt(&params, moved_state, started_tx).await;
        drop(done_tx.send(res));
    }));
    if let Ok(Some(remaining)) = started_rx.recv() {
        state.requests_started = prior_requests + 1;
        observer.on_request(state.requests_started, offset, remaining);
    }
    let (mut next_state, outcome) = done_rx.recv().map_err(|source| TransferError::Body {
        url: RedactedUrl::new(req.url),
        source: io::Error::other(source),
    })?;
    next_state.requests_started = state.requests_started;
    *state = next_state;
    Ok(outcome)
}

fn incomplete_error(
    req: &TransferRequest<'_>,
    state: &TransferState,
    body_error: Option<Error>,
) -> TransferError {
    body_error.map_or_else(
        || TransferError::Truncated {
            url: RedactedUrl::new(req.url),
            expected: state.expected_total.unwrap_or(0),
            received: state.bytes.len() as u64,
        },
        |source| TransferError::Request {
            url: RedactedUrl::new(req.url),
            source: source.without_url(),
        },
    )
}

fn handle_incomplete_body(
    req: &TransferRequest<'_>,
    state: &mut TransferState,
    eof_clean: bool,
    read_this_response: u64,
    reached_total: bool,
    body_error: Option<Error>,
) -> Result<(), TransferError> {
    let can_resume = state.can_resume(req.resume);
    let timed_out = body_error.as_ref().is_some_and(Error::is_timeout);
    if timed_out {
        if !can_resume || reached_total {
            state.reset_body();
        }
        return Ok(());
    }
    if req.resume == ResumePolicy::Validated {
        if !can_resume || reached_total || (eof_clean && read_this_response == 0) {
            state.reset_body();
        }
        return Ok(());
    }
    if reached_total {
        return Err(incomplete_error(req, state, body_error));
    }
    if can_resume && (!eof_clean || read_this_response > 0) {
        return Ok(());
    }
    Err(incomplete_error(req, state, body_error))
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
        let offset = if state.can_resume(req.resume) {
            state.bytes.len() as u64
        } else {
            0
        };
        let _ = req.deadline.remaining(req.url).inspect_err(|_| {
            observer.on_budget_expired(state.requests_started, offset);
        })?;

        let outcome = execute_attempt(req, observer, state, offset)?;

        match outcome {
            AttemptOutcome::ResponseTimeout => {
                observer.on_response_timeout(state.requests_started, offset);
            }
            AttemptOutcome::Restart { status } => {
                observer.on_response_status(state.requests_started, offset, status);
            }
            AttemptOutcome::BudgetExpired { status } => {
                if let Some(status) = status {
                    observer.on_response_status(state.requests_started, offset, status);
                }
                observer.on_budget_expired(state.requests_started, state.bytes.len() as u64);
                return Err(TransferError::Timeout {
                    url: RedactedUrl::new(req.url),
                });
            }
            AttemptOutcome::Fatal { status, error } => {
                if let Some(status) = status {
                    observer.on_response_status(state.requests_started, offset, status);
                }
                return Err(error);
            }
            AttemptOutcome::Body {
                status,
                eof_clean,
                read_this_response,
                body_error,
            } => {
                observer.on_response_status(state.requests_started, offset, status);
                let reached_total = state
                    .expected_total
                    .map_or(eof_clean, |total| (state.bytes.len() as u64) == total);
                let complete = eof_clean && reached_total;
                observer.on_body(state.requests_started, offset, state.bytes.len(), complete);
                if complete {
                    req.deadline.remaining(req.url).inspect_err(|_| {
                        observer
                            .on_budget_expired(state.requests_started, state.bytes.len() as u64);
                    })?;
                    return Ok((mem::take(&mut state.bytes), state.requests_started));
                }
                handle_incomplete_body(
                    req,
                    state,
                    eof_clean,
                    read_this_response,
                    reached_total,
                    body_error,
                )?;
            }
        }
    }
}
