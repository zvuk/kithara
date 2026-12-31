use bytes::Bytes;
use futures::{StreamExt, stream};
use http::StatusCode;
use kithara_platform::{
    CancelToken,
    time::{Duration, sleep, timeout},
    tokio,
};
use num_traits::{AsPrimitive, ToPrimitive};
use url::Url;

use crate::{
    ByteStream, HttpBody, RangeSpec,
    error::{NetError, Retryability},
    observe::Observer,
    platform::{Refetch, consts},
    range_response::ResponseRange,
    types::RetryPolicy,
};

struct State {
    inner: Option<HttpBody>,
    cancel: CancelToken,
    stall: Duration,
    first: ResponseRange,
    observer: Option<Observer>,
    refetch: Refetch,
    policy: RetryPolicy,
    resource: Url,
    resumes: u32,
    consumed: u64,
    to_skip: u64,
    span_remaining: Option<u64>,
}

impl State {
    fn accept_resumed(&mut self, resumed: ByteStream) -> Result<(), NetError> {
        let decoded_full_body = !consts::ENCODING_HEADER_TRACKS_BODY
            && resumed.response.span.is_none()
            && resumed.headers.get("content-encoding").is_none();
        let total = match resumed.response.total {
            None if decoded_full_body => self.first.total,
            total => total,
        };
        if let Some(expected) = self.first.total
            && total != Some(expected)
        {
            return Err(NetError::Decode(format!(
                "resumed response for {} changed total from {expected} to {total:?}",
                self.resource
            )));
        }
        self.first.total = total;
        if let Some(observer) = self.observer.as_ref() {
            observer
                .0
                .body_resumed(self.resumes, self.consumed, resumed.response.span.is_some());
        }
        self.to_skip = resumed.prefix_len();
        self.span_remaining = resumed.response.span;
        self.inner = Some(resumed.into_inner());
        Ok(())
    }

    fn reached_expected_len(&self) -> bool {
        self.first
            .expected_len()
            .is_some_and(|expected| self.consumed >= expected)
    }

    fn has_missing_bytes(&self) -> bool {
        self.first
            .expected_len()
            .is_some_and(|expected| self.consumed < expected)
    }

    fn next_range(&self) -> Result<RangeSpec, NetError> {
        let range = &self.first.resume;
        let start = range.start.checked_add(self.consumed).ok_or_else(|| {
            NetError::Decode(format!("resume offset overflow for {}", self.resource))
        })?;
        Ok(RangeSpec::new(start, range.end))
    }

    async fn resume(&mut self, mut cause: NetError) -> Result<(), NetError> {
        drop(self.inner.take());
        loop {
            if cause.retryability() == Retryability::Fatal {
                return Err(cause);
            }
            if self.resumes >= self.policy.max_retries || self.reached_expected_len() {
                if let Some(observer) = self.observer.as_ref() {
                    observer
                        .0
                        .retry_exhausted(self.resumes, self.consumed, &cause);
                }
                return Err(exhausted(self.resumes, cause));
            }
            if let NetError::Timeout = cause
                && let Some(observer) = self.observer.as_ref()
            {
                observer
                    .0
                    .body_stalled(self.consumed, self.first.expected_len(), self.stall);
            }
            let delay = self.policy.delay_for_attempt(self.resumes);
            self.resumes += 1;
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Err(NetError::Cancelled),
                () = sleep(delay) => {}
            }
            let range = self.next_range()?;
            let resumed = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Err(NetError::Cancelled),
                resumed = (self.refetch)(range) => resumed,
            };
            match resumed {
                Ok(resumed) => return self.accept_resumed(resumed),
                Err(NetError::Status { status, .. })
                    if status.get() == StatusCode::RANGE_NOT_SATISFIABLE.as_u16()
                        && self.has_missing_bytes() =>
                {
                    return Err(NetError::Decode(format!(
                        "HTTP 416 before the declared end of {}",
                        self.resource
                    )));
                }
                Err(error) => cause = error,
            }
        }
    }

    fn take(&mut self, mut bytes: Bytes) -> Result<Option<Bytes>, NetError> {
        let received: u64 = bytes.len().as_();
        let skip = self.to_skip.min(received);
        self.to_skip -= skip;
        let mut rest = bytes.split_off(skip.to_usize().unwrap_or(bytes.len()));
        let available: u64 = rest.len().as_();
        let mut accepted = self.first.expected_len().map_or(available, |expected| {
            expected.saturating_sub(self.consumed).min(available)
        });
        if let Some(remaining) = &mut self.span_remaining {
            accepted = accepted.min(*remaining);
            *remaining -= accepted;
        }
        if accepted < available {
            if self.first.span.is_none() {
                return Err(NetError::TooLarge {
                    bytes: self.consumed.saturating_add(available),
                    limit: self.consumed.saturating_add(accepted),
                });
            }
            rest.truncate(accepted.to_usize().unwrap_or(rest.len()));
        }
        self.consumed = self.consumed.saturating_add(accepted);
        Ok((!rest.is_empty()).then_some(rest))
    }
}

async fn next_chunk(st: &mut State) -> Option<Result<Bytes, NetError>> {
    if st.first.span.is_some() && st.reached_expected_len() {
        return None;
    }
    if st.cancel.is_cancelled() {
        return Some(Err(NetError::Cancelled));
    }
    let item = if st.first.span.is_some() && st.span_remaining == Some(0) {
        None
    } else {
        let body = st
            .inner
            .as_mut()
            .expect("invariant: the poll loop installs each response before reading it");
        tokio::select! {
            biased;
            result = timeout(st.stall, body.next()) => {
                result.unwrap_or(Some(Err(NetError::Timeout)))
            }
            () = st.cancel.cancelled() => Some(Err(NetError::Cancelled)),
        }
    };
    if item.is_none() && (st.to_skip > 0 || st.has_missing_bytes()) {
        return Some(Err(NetError::Network(
            "HTTP body ended before representation completion".to_owned(),
        )));
    }
    item
}

pub(crate) fn resumable_body(
    mut first: ByteStream,
    refetch: Refetch,
    resource: Url,
    stall: Duration,
    policy: RetryPolicy,
    cancel: CancelToken,
    observer: Option<Observer>,
) -> ByteStream {
    let to_skip = first.prefix_len();
    let state = State {
        inner: Some(first.inner),
        cancel,
        stall,
        first: first.response.clone(),
        observer,
        refetch,
        policy,
        resource,
        resumes: 0,
        consumed: 0,
        to_skip,
        span_remaining: first.response.span,
    };
    first.inner = Box::pin(stream::unfold(Some(state), |st| async move {
        let mut st = st?;
        loop {
            let cause = match next_chunk(&mut st).await {
                Some(Ok(bytes)) => match st.take(bytes) {
                    Ok(Some(out)) => return Some((Ok(out), Some(st))),
                    Ok(None) => continue,
                    Err(error) => return Some((Err(error), None)),
                },
                None => return None,
                Some(Err(cause)) => cause,
            };
            if let Err(terminal) = st.resume(cause).await {
                return Some((Err(terminal), None));
            }
        }
    }));
    first
}

/// Terminal error after the retry budget is exhausted, wrapping the cause
/// (the last transient chunk error, or `Timeout` for a pure stall). Both the
/// stall and the transient-chunk-error exhaustion paths funnel through here
/// so the consumer always sees one `Fatal` [`NetError::RetryExhausted`].
pub(crate) fn exhausted(max_retries: u32, source: NetError) -> NetError {
    NetError::RetryExhausted {
        max_retries,
        source: Box::new(source),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        num::NonZeroU16,
        sync::atomic::{AtomicU64, Ordering},
    };

    use kithara_platform::{
        sync::{Arc, Mutex},
        time::Instant,
    };
    use kithara_test_utils::{cancel_token, kithara};

    use super::*;
    use crate::{observe::NetObserver, transport::external_body, types::Headers};

    mod consts {
        use super::*;

        pub(super) const BODY_LEN: u64 = 6;
        pub(super) const RESUME_OFFSET: u64 = 3;
        pub(super) const SINGLE_RETRY: u32 = 1;
        pub(super) const STALL: Duration = Duration::from_millis(40);
        pub(super) const STATUS_NOT_FOUND: u16 = 404;
        pub(super) const STATUS_UNAUTHORIZED: u16 = 401;
        pub(super) const TWO_RETRIES: u32 = 2;
    }

    struct StallSignal {
        seen: AtomicU64,
        signal: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        at: u64,
    }

    impl StallSignal {
        fn nth(at: u64, signal: tokio::sync::oneshot::Sender<()>) -> Self {
            Self {
                at,
                seen: AtomicU64::new(0),
                signal: Mutex::new(Some(signal)),
            }
        }
    }

    impl NetObserver for StallSignal {
        fn body_stalled(&self, _consumed: u64, _expected: Option<u64>, _stall: Duration) {
            if self.seen.fetch_add(1, Ordering::SeqCst) + 1 != self.at {
                return;
            }
            if let Some(sender) = self.signal.lock().take() {
                sender.send(()).ok();
            }
        }
    }

    fn policy(max_retries: u32) -> RetryPolicy {
        RetryPolicy::builder()
            .max_retries(max_retries)
            .base_delay(Duration::from_millis(1))
            .max_delay(Duration::from_millis(5))
            .build()
    }

    fn test_url() -> Url {
        Url::parse("https://example.com/audio.bin").expect("test URL")
    }

    fn byte_stream(chunks: Vec<Result<Bytes, NetError>>) -> ByteStream {
        ByteStream::new(Headers::default(), Box::pin(stream::iter(chunks)))
    }

    fn byte_stream_with_len(len: u64, chunks: Vec<Result<Bytes, NetError>>) -> ByteStream {
        let mut headers = Headers::default();
        headers.insert("content-length", len.to_string());
        ByteStream::new(headers, Box::pin(stream::iter(chunks)))
    }

    fn withheld() -> ByteStream {
        ByteStream::new(Headers::default(), Box::pin(stream::pending()))
    }

    async fn collect(mut body: ByteStream) -> Result<Vec<u8>, NetError> {
        let mut out = Vec::new();
        while let Some(item) = body.next().await {
            out.extend_from_slice(item?.as_ref());
        }
        Ok(out)
    }

    #[kithara::test(tokio)]
    async fn a_full_resume_cannot_hide_bytes_after_the_declared_end() {
        let first = byte_stream_with_len(consts::BODY_LEN, vec![Ok(Bytes::from_static(b"abc"))]);
        let refetch: Refetch = Box::new(|range| {
            assert_eq!(range.start, consts::RESUME_OFFSET);
            Box::pin(async move {
                let mut resumed = byte_stream_with_len(
                    consts::BODY_LEN,
                    vec![
                        Ok(Bytes::from_static(b"abcdef")),
                        Ok(Bytes::from_static(b"g")),
                    ],
                );
                resumed.response.resume = range;
                Ok(resumed)
            })
        });
        let mut body = resumable_body(
            first,
            refetch,
            test_url(),
            consts::STALL,
            policy(consts::SINGLE_RETRY),
            cancel_token(),
            None,
        );
        assert_eq!(body.next().await.expect("prefix").expect("data"), "abc");
        assert_eq!(body.next().await.expect("suffix").expect("data"), "def");
        assert!(matches!(
            body.next().await,
            Some(Err(NetError::TooLarge { bytes, limit }))
                if limit == consts::BODY_LEN && bytes == limit + 1
        ));
        assert!(body.next().await.is_none());
    }

    #[kithara::test(tokio)]
    async fn failed_body_is_dropped_before_refetch() {
        let resource = Arc::new(());
        let outstanding = Arc::downgrade(&resource);
        let pending_body = stream::unfold(resource, |resource| async move {
            pending::<()>().await;
            Some((Ok(Bytes::new()), resource))
        });
        let first = ByteStream::new(Headers::default(), external_body(Box::pin(pending_body)));
        let refetch: Refetch = Box::new(move |_| {
            assert!(
                outstanding.upgrade().is_none(),
                "failed response is still alive at refetch"
            );
            Box::pin(async { Ok(byte_stream(vec![Ok(Bytes::from_static(b"done"))])) })
        });
        let body = resumable_body(
            first,
            refetch,
            test_url(),
            consts::STALL,
            policy(1),
            CancelToken::never(),
            None,
        );
        assert_eq!(collect(body).await.unwrap(), b"done");
    }

    #[kithara::test(tokio, timeout(Long))]
    async fn withheld_body_exhausts_bounded() {
        let refetch: Refetch = Box::new(|_| Box::pin(async { Ok(withheld()) }));
        let started = Instant::now();
        let result = collect(resumable_body(
            withheld(),
            refetch,
            test_url(),
            consts::STALL,
            policy(2),
            CancelToken::never(),
            None,
        ))
        .await;
        let elapsed = started.elapsed();
        assert!(
            matches!(result, Err(NetError::RetryExhausted { .. })),
            "withheld body must terminate with RetryExhausted, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "must be bounded ({elapsed:?})"
        );
    }

    #[kithara::test(tokio, timeout(Long))]
    async fn live_body_passes_through() {
        let refetch: Refetch = Box::new(|_| Box::pin(async { Ok(byte_stream(vec![])) }));
        let body = byte_stream(vec![
            Ok(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"def")),
        ]);
        let out = collect(resumable_body(
            body,
            refetch,
            test_url(),
            consts::STALL,
            policy(2),
            CancelToken::never(),
            None,
        ))
        .await
        .expect("live body must pass through");
        assert_eq!(out, b"abcdef");
    }

    #[kithara::test(tokio, multi_thread, timeout(Quick))]
    async fn cancellation_interrupts_an_inflight_refetch() {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered = Arc::new(Mutex::new(Some(entered_tx)));
        let refetch: Refetch = Box::new(move |_| {
            let entered = Arc::clone(&entered);
            Box::pin(async move {
                if let Some(sender) = entered.lock().take() {
                    sender.send(()).ok();
                }
                pending::<Result<ByteStream, NetError>>().await
            })
        });
        let cancel = CancelToken::root();
        let trigger = cancel.clone();
        tokio::task::spawn(async move {
            entered_rx.await.expect("refetch must start");
            trigger.cancel();
        });
        let first = byte_stream(vec![Err(NetError::Network("reset".to_string()))]);

        let result = collect(resumable_body(
            first,
            refetch,
            test_url(),
            consts::STALL,
            policy(1),
            cancel,
            None,
        ))
        .await;

        assert!(matches!(result, Err(NetError::Cancelled)));
    }

    #[kithara::test(tokio, multi_thread, timeout(Quick))]
    async fn cancellation_interrupts_retry_backoff() {
        // `delay_for_attempt(0)` is ZERO - the first retry is immediate, so a
        // cancel aimed at it races a sleep of no length and proves nothing about
        // a backoff. The SECOND stall is the first one followed by a real wait,
        // so that is the one this test cancels: the 60s the cancel must cut
        // short is longer than any scheduling slack, which is what makes the
        // outcome independent of who wins the race to run.
        let (stalled_tx, stalled_rx) = tokio::sync::oneshot::channel();
        let observer = Observer(Arc::new(StallSignal::nth(2, stalled_tx)));
        let cancel = CancelToken::root();
        let trigger = cancel.clone();
        tokio::task::spawn(async move {
            stalled_rx.await.expect("body must stall twice");
            trigger.cancel();
        });
        let refetches = Arc::new(AtomicU64::new(0));
        let refetch: Refetch = Box::new(move |_| {
            // Counted on POLL, not on call: `tokio::select!` builds every
            // branch's future before it polls the biased cancel arm, so the
            // closure runs even for a re-fetch that is never awaited.
            let refetches = Arc::clone(&refetches);
            Box::pin(async move {
                assert_eq!(
                    refetches.fetch_add(1, Ordering::SeqCst),
                    0,
                    "cancelled backoff must not re-fetch"
                );
                Ok(withheld())
            })
        });
        let long_backoff = RetryPolicy::builder()
            .max_retries(2)
            .base_delay(Duration::from_secs(60))
            .max_delay(Duration::from_secs(60))
            .build();

        let result = collect(resumable_body(
            withheld(),
            refetch,
            test_url(),
            consts::STALL,
            long_backoff,
            cancel,
            Some(observer),
        ))
        .await;

        assert!(matches!(result, Err(NetError::Cancelled)));
    }

    #[derive(Default)]
    struct ExhaustionCount(AtomicU64);

    impl NetObserver for ExhaustionCount {
        fn retry_exhausted(&self, _max_retries: u32, _consumed: u64, _error: &NetError) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[kithara::test(tokio)]
    async fn a_reset_after_the_last_resumed_byte_exhausts_once() {
        let first = byte_stream_with_len(consts::BODY_LEN, vec![Ok(Bytes::from_static(b"abc"))]);
        let refetch: Refetch = Box::new(|range| {
            assert_eq!(range.start, consts::RESUME_OFFSET);
            Box::pin(async move {
                let mut resumed = byte_stream_with_len(
                    consts::BODY_LEN,
                    vec![
                        Ok(Bytes::from_static(b"abcdef")),
                        Err(NetError::Network("reset".into())),
                    ],
                );
                resumed.response.resume = range;
                Ok(resumed)
            })
        });
        let count = Arc::new(ExhaustionCount::default());
        let mut body = resumable_body(
            first,
            refetch,
            test_url(),
            consts::STALL,
            policy(consts::SINGLE_RETRY),
            cancel_token(),
            Some(Observer(count.clone())),
        );
        assert_eq!(body.next().await.expect("prefix").expect("data"), "abc");
        assert_eq!(body.next().await.expect("suffix").expect("data"), "def");
        let error = body.next().await.expect("terminal").expect_err("reset");
        assert_eq!(error.retryability(), Retryability::Fatal);
        assert!(matches!(error.cause(), NetError::Network(_)));
        assert!(matches!(
            error,
            NetError::RetryExhausted {
                max_retries: consts::SINGLE_RETRY,
                ..
            }
        ));
        assert!(body.next().await.is_none());
        assert_eq!(count.0.load(Ordering::SeqCst), 1);
    }

    fn status_error(code: u16) -> NetError {
        NetError::Status {
            status: NonZeroU16::new(code).expect("non-zero HTTP status"),
            url: None,
            body: None,
            retry_after_secs: None,
        }
    }

    #[kithara::test(tokio, timeout(Long))]
    #[case::status_404(consts::SINGLE_RETRY, status_error(consts::STATUS_NOT_FOUND))]
    #[case::status_401(consts::SINGLE_RETRY, status_error(consts::STATUS_UNAUTHORIZED))]
    #[case::decode(
        consts::SINGLE_RETRY,
        NetError::Decode("invalid resumed payload".to_string())
    )]
    #[case::status_404_stops_with_budget_left(
        consts::TWO_RETRIES,
        status_error(consts::STATUS_NOT_FOUND)
    )]
    async fn fatal_reopen_error_terminates_without_exhaustion(
        #[case] max_retries: u32,
        #[case] cause: NetError,
    ) {
        let refetches = Arc::new(AtomicU64::new(0));
        let seen_refetches = Arc::clone(&refetches);
        let returned = cause.clone();
        let refetch: Refetch = Box::new(move |range| {
            assert_eq!(range.start, consts::RESUME_OFFSET);
            seen_refetches.fetch_add(1, Ordering::SeqCst);
            let error = returned.clone();
            Box::pin(async move { Err(error) })
        });
        let first = byte_stream_with_len(
            consts::BODY_LEN,
            vec![
                Ok(Bytes::from_static(b"abc")),
                Err(NetError::Network("reset".to_string())),
            ],
        );
        let exhaustions = Arc::new(ExhaustionCount::default());

        let result = collect(resumable_body(
            first,
            refetch,
            test_url(),
            consts::STALL,
            policy(max_retries),
            cancel_token(),
            Some(Observer(Arc::clone(&exhaustions) as Arc<dyn NetObserver>)),
        ))
        .await;

        assert_eq!(
            refetches.load(Ordering::SeqCst),
            1,
            "fatal reopen must not retry"
        );
        assert_eq!(
            exhaustions.0.load(Ordering::SeqCst),
            0,
            "fatal reopen must not report exhaustion"
        );
        match (&result, &cause) {
            (
                Err(NetError::Status { status: actual, .. }),
                NetError::Status {
                    status: expected, ..
                },
            ) => assert_eq!(actual, expected),
            (Err(NetError::Decode(actual)), NetError::Decode(expected)) => {
                assert_eq!(actual, expected);
            }
            other => panic!("expected raw fatal reopen error {cause:?}, got {other:?}"),
        }
    }
}
