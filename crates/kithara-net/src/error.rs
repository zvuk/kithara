use std::{fmt::Write, num::NonZeroU16};

use kithara_platform::time::SystemTime;
use thiserror::Error;
use url::Url;

pub type NetResult<T> = Result<T, NetError>;

/// Keep at most 200 Unicode characters of an HTTP error body and append
/// its original length with the backend's diagnostic ellipsis.
pub(crate) fn truncate_error_body(mut body: String, ellipsis: &str) -> String {
    const MAX_ERROR_BODY_CHARS: usize = 200;

    let total = body.chars().count();
    if total <= MAX_ERROR_BODY_CHARS {
        return body;
    }
    let cut_at = body
        .char_indices()
        .nth(MAX_ERROR_BODY_CHARS)
        .map_or(body.len(), |(index, _)| index);
    body.truncate(cut_at);
    let _ = write!(body, "{ellipsis}(truncated, {total} chars total)");
    body
}

/// Centralized error type for kithara-net.
#[non_exhaustive]
#[derive(Debug, Error, Clone)]
pub enum NetError {
    #[error("HTTP {status}: {body:?} for URL: {url:?}")]
    Status {
        status: NonZeroU16,
        /// The request URL, boxed because `Url` is large and this error is
        /// returned by value.
        url: Option<Box<Url>>,
        body: Option<String>,
        /// The delay an HTTP 429 or 503 named in `Retry-After`, in whole
        /// seconds.
        retry_after_secs: Option<u64>,
    },
    #[error("Timeout")]
    Timeout,
    #[error("Network error: {0}")]
    Network(String),
    #[error("Decode error: {0}")]
    Decode(String),
    #[error("Request failed after {max_retries} retries: {source}")]
    RetryExhausted { max_retries: u32, source: Box<Self> },
    #[error("Cancelled")]
    Cancelled,
    #[error("Invalid content-type: {0}")]
    InvalidContentType(String),
    #[error("HTTP transport protocol violated: {0}")]
    Protocol(String),
    #[error("no HTTP transport installed in this process")]
    NoTransport,
    #[error("request refused: {0}")]
    Refused(String),
    /// The response declared or delivered more body bytes than the request
    /// allows; the transfer ended there. `bytes` is the declared length, or
    /// what had arrived when the transfer ended.
    #[error("response body of {bytes} bytes, past the {limit} the request allows")]
    TooLarge { bytes: u64, limit: u64 },
}

/// Whether a failed request is worth retrying. Decided from the typed
/// [`NetError`] discriminant, never from substring matching on the message.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retryability {
    Transient,
    Fatal,
}

impl NetError {
    /// HTTP 408 Request Timeout.
    const HTTP_REQUEST_TIMEOUT: u16 = 408;

    /// Minimum HTTP status code for server errors (5xx).
    const HTTP_SERVER_ERROR_MIN: u16 = 500;

    /// HTTP 503 Service Unavailable.
    const HTTP_SERVICE_UNAVAILABLE: u16 = 503;

    /// HTTP 429 Too Many Requests.
    const HTTP_TOO_MANY_REQUESTS: u16 = 429;

    /// Whether a later resource request can answer differently, distinct from retrying this request now.
    /// Classifies spent budgets by their underlying cause: transient status/reachability with no delivered
    /// resource may recover. Timeout means the resumed transfer stalled and is terminal for blocking reads;
    /// missing, undecodable or cancelled resources cannot answer differently.
    #[must_use]
    pub fn can_answer_later(&self) -> bool {
        let cause = self.cause();
        match cause {
            Self::Network(_) => true,
            Self::Status { .. } => cause.retryability() == Retryability::Transient,
            _ => false,
        }
    }

    /// The failure a spent retry budget was retrying: [`Self::RetryExhausted`]
    /// resolves to what it wrapped, every other variant to itself.
    #[must_use]
    pub fn cause(&self) -> &Self {
        match self {
            Self::RetryExhausted { source, .. } => source.cause(),
            other => other,
        }
    }

    /// Extract optional `Retry-After` delay seconds for HTTP 429 and 503 responses.
    pub(crate) fn retry_after_for_status(
        status: u16,
        header_value: Option<&str>,
        now: SystemTime,
    ) -> Option<u64> {
        if status != Self::HTTP_TOO_MANY_REQUESTS && status != Self::HTTP_SERVICE_UNAVAILABLE {
            return None;
        }
        parse_retry_after(header_value?, now)
    }

    /// Classifies the error for retry decisioning via its typed variant.
    #[must_use]
    pub fn retryability(&self) -> Retryability {
        self.into()
    }

    /// Creates a timeout error.
    #[must_use]
    pub const fn timeout() -> Self {
        Self::Timeout
    }
}

impl From<&NetError> for Retryability {
    fn from(error: &NetError) -> Self {
        match error {
            NetError::Status { status, .. } => {
                let code = status.get();
                if code >= NetError::HTTP_SERVER_ERROR_MIN
                    || code == NetError::HTTP_TOO_MANY_REQUESTS
                    || code == NetError::HTTP_REQUEST_TIMEOUT
                {
                    Self::Transient
                } else {
                    Self::Fatal
                }
            }
            NetError::Timeout | NetError::Network(_) => Self::Transient,
            NetError::Decode(_)
            | NetError::RetryExhausted { .. }
            | NetError::Cancelled
            | NetError::InvalidContentType(_)
            | NetError::Protocol(_)
            | NetError::NoTransport
            | NetError::Refused(_)
            | NetError::TooLarge { .. } => Self::Fatal,
        }
    }
}

/// Parse an HTTP `Retry-After` header value into whole seconds to wait from
/// `now`. A delay-seconds value is read exactly; an HTTP-date is measured
/// against `now` and rounded up, clamped to `Some(0)` once it has passed so
/// clock skew never erases the hint. A value that is neither answers `None`.
pub(crate) fn parse_retry_after(raw: &str, now: SystemTime) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok();
    }
    let target = httpdate::parse_http_date(trimmed).ok()?;
    let epoch = httpdate::parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT").ok()?;
    let target = target.duration_since(epoch).ok()?;
    let now = now.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let remaining = target.saturating_sub(now);
    let ceil_bump = u64::from(remaining.subsec_nanos() > 0);
    Some(remaining.as_secs().saturating_add(ceil_bump))
}

#[cfg(test)]
mod tests {
    mod kithara {
        pub(crate) use kithara_test_macros::test;
    }

    use std::mem::size_of;

    use kithara_platform::time::Duration;

    use super::*;

    #[kithara::test]
    fn net_error_stays_small_enough_to_return() {
        assert!(
            size_of::<NetError>() < 128,
            "NetError is {} bytes",
            size_of::<NetError>()
        );
    }

    #[kithara::test]
    #[case::empty(String::new(), "...", String::new())]
    #[case::short("x".repeat(199), "...", "x".repeat(199))]
    #[case::at_limit("x".repeat(200), "...", "x".repeat(200))]
    #[case::ascii(
        "x".repeat(201),
        "...",
        format!("{}...(truncated, 201 chars total)", "x".repeat(200))
    )]
    #[case::unicode_at_limit("\u{e9}".repeat(200), "\u{2026}", "\u{e9}".repeat(200))]
    #[case::unicode(
        "\u{e9}".repeat(201),
        "\u{2026}",
        format!("{}\u{2026}(truncated, 201 chars total)", "\u{e9}".repeat(200))
    )]
    fn error_body_preserves_character_limit_and_backend_suffix(
        #[case] body: String,
        #[case] ellipsis: &str,
        #[case] expected: String,
    ) {
        assert_eq!(truncate_error_body(body, ellipsis), expected);
    }

    /// A boxed request URL as the error carries it.
    fn test_url(raw: &str) -> Box<Url> {
        Box::new(Url::parse(raw).expect("BUG: hard-coded test URL is valid"))
    }

    fn nz(status: u16) -> NonZeroU16 {
        NonZeroU16::new(status).expect("BUG: hard-coded test status is non-zero")
    }

    #[kithara::test(tokio)]
    #[case::timeout_error(NetError::timeout(), NetError::Timeout)]
    async fn test_error_creation_methods(
        #[case] created_error: NetError,
        #[case] expected_error: NetError,
    ) {
        match (created_error, expected_error) {
            (NetError::Timeout, NetError::Timeout) => (),
            _ => panic!("Errors don't match"),
        }
    }

    #[kithara::test(tokio)]
    #[case::timeout(NetError::Timeout, Retryability::Transient)]
    #[case::network(NetError::Network("connection reset".to_string()), Retryability::Transient)]
    #[case::status_500(NetError::Status { status: nz(500), url: Some(test_url("http://example.com")), body: None, retry_after_secs: None }, Retryability::Transient)]
    #[case::status_429(NetError::Status { status: nz(429), url: Some(test_url("http://example.com")), body: None, retry_after_secs: Some(30) }, Retryability::Transient)]
    #[case::status_408(NetError::Status { status: nz(408), url: Some(test_url("http://example.com")), body: None, retry_after_secs: None }, Retryability::Transient)]
    #[case::status_404(NetError::Status { status: nz(404), url: Some(test_url("http://example.com")), body: None, retry_after_secs: None }, Retryability::Fatal)]
    #[case::decode(NetError::Decode("invalid body".to_string()), Retryability::Fatal)]
    #[case::retry_exhausted(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Timeout) }, Retryability::Fatal)]
    #[case::invalid_content_type(NetError::InvalidContentType("text/html".to_string()), Retryability::Fatal)]
    #[case::protocol(NetError::Protocol("a second response".to_string()), Retryability::Fatal)]
    #[case::no_transport(NetError::NoTransport, Retryability::Fatal)]
    #[case::refused(NetError::Refused("cleartext not permitted".to_string()), Retryability::Fatal)]
    #[case::too_large(NetError::TooLarge { bytes: 9, limit: 8 }, Retryability::Fatal)]
    async fn test_retryability(#[case] error: NetError, #[case] expected: Retryability) {
        assert_eq!(error.retryability(), expected);
    }

    /// A spent budget says nothing about the resource, so the question is put to
    /// what the budget was retrying — however many times the promotion was
    /// applied. A refusal and an absent host can answer differently later; a
    /// stalled transfer, a missing resource and a cancel cannot.
    #[kithara::test(tokio)]
    #[case::refused(NetError::Status { status: nz(503), url: None, body: None, retry_after_secs: None }, true)]
    #[case::exhausted_on_refusal(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Status { status: nz(503), url: None, body: None, retry_after_secs: Some(15) }) }, true)]
    #[case::exhausted_on_throttle(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Status { status: nz(429), url: None, body: None, retry_after_secs: Some(30) }) }, true)]
    #[case::exhausted_on_transport(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Network("connection closed".to_string())) }, true)]
    #[case::exhausted_twice(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Network("connection closed".to_string())) }) }, true)]
    #[case::stalled_transfer(NetError::Timeout, false)]
    #[case::exhausted_on_stall(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Timeout) }, false)]
    #[case::missing(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Status { status: nz(404), url: None, body: None, retry_after_secs: None }) }, false)]
    #[case::undecodable(NetError::Decode("bad box".to_string()), false)]
    #[case::cancelled(NetError::Cancelled, false)]
    async fn can_answer_later_outlives_the_budget(#[case] error: NetError, #[case] expected: bool) {
        assert_eq!(error.can_answer_later(), expected);
    }

    #[kithara::test(tokio)]
    #[case::timeout(NetError::Timeout, "Timeout")]
    #[case::network(NetError::Network("dns failure".to_string()), "Network error: dns failure")]
    #[case::status_with_details(
        NetError::Status { status: nz(404), url: Some(test_url("http://example.com/test")), body: Some("Not found".to_string()), retry_after_secs: None },
        "HTTP 404: Some(\"Not found\") for URL: Some("
    )]
    async fn test_error_display(#[case] error: NetError, #[case] expected_prefix: &str) {
        let display = error.to_string();
        assert!(
            display.starts_with(expected_prefix),
            "Expected display to start with '{}', got '{}'",
            expected_prefix,
            display
        );
    }

    #[kithara::test(tokio)]
    async fn test_retry_exhausted_display() {
        let source = Box::new(NetError::Timeout);
        let error = NetError::RetryExhausted {
            source,
            max_retries: 3,
        };

        let display = error.to_string();
        assert!(display.contains("Request failed after 3 retries: Timeout"));
    }

    #[kithara::test(tokio)]
    #[case::timeout(NetError::Timeout)]
    #[case::status(NetError::Status { status: nz(500), url: Some(test_url("http://example.com")), body: None, retry_after_secs: None })]
    #[case::network(NetError::Network("reset".to_string()))]
    #[case::retry_exhausted(NetError::RetryExhausted { max_retries: 3, source: Box::new(NetError::Timeout) })]
    async fn test_error_cloning(#[case] error: NetError) {
        let cloned = error.clone();

        assert_eq!(error.to_string(), cloned.to_string());

        assert_eq!(error.retryability(), cloned.retryability());
    }

    #[kithara::test(tokio)]
    #[case::timeout(NetError::Timeout)]
    #[case::status(NetError::Status { status: nz(404), url: Some(test_url("http://example.com")), body: None, retry_after_secs: None })]
    async fn test_error_debug(#[case] error: NetError) {
        let debug_output = format!("{:?}", error);

        match error {
            NetError::Timeout => assert!(debug_output.contains("Timeout")),
            NetError::Status { .. } => assert!(debug_output.contains("Status")),
            _ => (),
        }
    }

    #[kithara::test]
    #[case::integer_delay(429, Some("30"), 784_111_700, 0, Some(30))]
    #[case::delay_beyond_32_bits(429, Some("4294967296"), 784_111_700, 0, Some(4_294_967_296))]
    #[case::integer_zero(503, Some("0"), 784_111_700, 0, Some(0))]
    #[case::imf_fixdate_exact(429, Some("Sun, 06 Nov 1994 08:49:37 GMT"), 784_111_700, 0, Some(77))]
    #[case::imf_fixdate_subsec_ceil(
        503,
        Some("Sun, 06 Nov 1994 08:49:37 GMT"),
        784_111_747,
        250_000_000,
        Some(30)
    )]
    #[case::rfc850_date(429, Some("Sunday, 06-Nov-94 08:49:37 GMT"), 784_111_747, 0, Some(30))]
    #[case::asctime_date(503, Some("Sun Nov  6 08:49:37 1994"), 784_111_747, 0, Some(30))]
    #[case::past_http_date(429, Some("Sun, 06 Nov 1994 08:49:37 GMT"), 784_111_800, 0, Some(0))]
    #[case::http_date_at_now(429, Some("Sun, 06 Nov 1994 08:49:37 GMT"), 784_111_777, 0, Some(0))]
    #[case::absent_header(429, None, 784_111_700, 0, None)]
    #[case::empty_header(429, Some("   "), 784_111_700, 0, None)]
    #[case::negative_delay(429, Some("-10"), 784_111_700, 0, None)]
    #[case::fractional_delay(429, Some("12.5"), 784_111_700, 0, None)]
    #[case::malformed_text(503, Some("not-a-date"), 784_111_700, 0, None)]
    #[case::out_of_range_day(429, Some("Sun, 32 Nov 1994 08:49:37 GMT"), 784_111_700, 0, None)]
    #[case::other_status_ignores_header(404, Some("30"), 784_111_700, 0, None)]
    fn retry_after_parsing_covers_429_503_and_malformed_headers(
        #[case] status: u16,
        #[case] header: Option<&str>,
        #[case] now_secs: u64,
        #[case] now_nanos: u32,
        #[case] expected: Option<u64>,
    ) {
        let now = SystemTime::UNIX_EPOCH + Duration::new(now_secs, now_nanos);
        assert_eq!(
            NetError::retry_after_for_status(status, header, now),
            expected
        );
    }

    #[kithara::test(tokio)]
    async fn test_net_result_type() {
        let ok_result: NetResult<i32> = Ok(42);
        assert!(ok_result.is_ok());
        assert!(matches!(ok_result, Ok(42)));

        let err_result: NetResult<i32> = Err(NetError::Timeout);
        assert!(err_result.is_err());

        match err_result {
            Err(NetError::Timeout) => (),
            _ => panic!("Expected Timeout error"),
        }
    }
}
