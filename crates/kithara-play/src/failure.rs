use std::{
    error::Error as StdError,
    io::{Error as IoError, ErrorKind},
    iter::successors,
};

use kithara_audio::{DecodeErrorKind, TrackFailureKind};
use kithara_decode::DecodeError;
use kithara_drm::DrmError;
use kithara_file::FileError;
use kithara_hls::{HlsError, HlsFailure, RegisteredKeyAuth};
use kithara_net::NetError;
use kithara_render::{LoadRefusal, bridge::PlaybackFault};
use kithara_storage::StorageError;
use kithara_stream::SourceError as StreamSourceError;

use crate::{consts, error::PlayError};

/// Why an item load or playback failed, for choosing a recovery action
/// without reading diagnostic text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceFailureKind {
    /// The server answered 401: the caller's credential has expired.
    AuthExpired,
    /// The server refused the request for this caller: 403, or a transport
    /// that refused the request.
    Forbidden,
    /// The resource is not served: 404, 410, 451, a missing variant or
    /// segment, or a file that does not exist.
    Unavailable,
    /// The server throttled the request with 429. `retry_after_secs` is the
    /// delay its `Retry-After` header named.
    RateLimited { retry_after_secs: Option<u64> },
    /// No route to the source exists: no transport, or an unreachable host,
    /// network, or address.
    Offline,
    /// A fault a later request can survive: a timeout, 408, a 5xx status, or
    /// a dropped connection.
    TransientNetwork,
    /// The requested byte range cannot be served: 416, or a seek past the
    /// addressable media.
    UnsupportedRange,
    /// The DRM key request or decryption was refused.
    DrmKeyRefused,
    /// The media cannot be read: an unsupported codec or container, a parse
    /// or probe failure, or invalid data.
    UnsupportedMedia,
    /// The load or playback was cancelled, or its reader was interrupted
    /// before it could finish.
    Cancelled,
    /// A failure no other kind names.
    Other,
}

/// A failure's typed kind with the diagnostic text that explains it.
#[derive(Clone, Debug, PartialEq, Eq, derive_more::Display)]
#[display("{detail}")]
pub struct SourceFailure {
    /// Safe registered-key authentication facts, when the chain carries them.
    pub drm_auth: Option<RegisteredKeyAuth>,
    pub kind: SourceFailureKind,
    pub detail: String,
}

/// How strongly a link's classification counts when a chain holds several.
/// A smaller rank wins; the first link wins a tie. Cancellation anywhere in
/// the chain outranks every other cause. A DRM refusal outranks other typed
/// causes (HTTP status, transport, playlist, decoder, or storage error).
/// `io::ErrorKind` ranks last and only narrows unnamed failures.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Cancelled,
    Drm,
    Cause,
    IoKind,
}

impl SourceFailure {
    /// The failure `error`'s chain describes. A failure already classified in
    /// the chain returns as is. Otherwise the kind comes from typed causes and
    /// `detail` from the error's message. Nothing
    /// here reads formatted text, so a 404 whose body says "401 unauthorized"
    /// stays [`SourceFailureKind::Unavailable`]. The caller passes the error
    /// that carries the failure itself, not a `#[error(transparent)]` wrapper
    /// around it, which `source()` steps over.
    #[must_use]
    pub fn classify(error: &(dyn StdError + 'static)) -> Self {
        if let Some(classified) = classified_in_chain(error) {
            return classified.clone();
        }
        let mut failure = Self::new(SourceFailureKind::classify(error), error.to_string());
        failure.drm_auth = registered_key_auth_in_chain(error);
        failure
    }

    /// A failure whose kind is known at the site that reports it.
    #[must_use]
    pub fn new<D: Into<String>>(kind: SourceFailureKind, detail: D) -> Self {
        Self {
            drm_auth: None,
            kind,
            detail: detail.into(),
        }
    }
}

impl SourceFailureKind {
    /// The kind `error`'s chain describes. The chain is walked once, stepping
    /// into `io::Error` payloads. The strongest typed cause wins: cancellation,
    /// DRM refusal, other typed cause, then `io::ErrorKind`. Nothing here
    /// reads formatted text, so a 404 whose body
    /// says "401 unauthorized" stays [`Self::Unavailable`].
    #[must_use]
    pub fn classify(error: &(dyn StdError + 'static)) -> Self {
        let mut best: Option<(Priority, Self)> = None;
        for link in chain(error) {
            if let Some(candidate) = classify_link(link)
                && best.is_none_or(|(rank, _)| candidate.0 < rank)
            {
                best = Some(candidate);
                if candidate.0 == Priority::Cancelled {
                    break;
                }
            }
        }
        best.map_or(Self::Other, |(_, kind)| kind)
    }
}

/// The failure the chain already carries: a [`PlayError::ItemFailed`] keeps
/// the kind and detail it was first classified with.
fn classified_in_chain<'e>(error: &'e (dyn StdError + 'static)) -> Option<&'e SourceFailure> {
    chain(error).find_map(|link| match link.downcast_ref::<PlayError>() {
        Some(PlayError::ItemFailed(failure)) => Some(failure),
        _ => None,
    })
}

/// Registered-key authentication facts the chain already carries as a typed cause.
fn registered_key_auth_in_chain(error: &(dyn StdError + 'static)) -> Option<RegisteredKeyAuth> {
    chain(error).find_map(|link| {
        link.downcast_ref::<HlsError>()
            .and_then(HlsError::registered_key_auth)
    })
}

/// The network failure behind a load error, if the load failed on the network
/// at all, through the wrappers that hide their payload from
/// [`StdError::source`].
#[must_use]
pub fn find_net_cause<'e>(error: &'e (dyn StdError + 'static)) -> Option<&'e NetError> {
    chain(error).find_map(|link| link.downcast_ref::<NetError>())
}

/// The links of `error`'s chain, outermost first, bounded so a malformed cycle
/// ends.
fn chain<'e>(
    error: &'e (dyn StdError + 'static),
) -> impl Iterator<Item = &'e (dyn StdError + 'static)> + use<'e> {
    successors(Some(error), |link| next_link(*link)).take(consts::SOURCE_FAILURE_CHAIN_DEPTH)
}

/// The next link of a chain. An `io::Error` payload and a
/// `#[error(transparent)]` wrapper such as [`LoadRefusal::Open`] report
/// their inner error's source instead of the inner error. A plain
/// `source()` walk skips the typed cause, so both are entered explicitly.
fn next_link<'e>(link: &'e (dyn StdError + 'static)) -> Option<&'e (dyn StdError + 'static)> {
    if let Some(payload) = link.downcast_ref::<IoError>().and_then(IoError::get_ref) {
        return Some(payload);
    }
    if let Some(LoadRefusal::Open(decode)) = link.downcast_ref::<LoadRefusal>() {
        return Some(decode);
    }
    if let Some(StreamSourceError::Other(inner)) = link.downcast_ref::<StreamSourceError>() {
        return Some(inner.as_ref());
    }
    link.source()
}

fn classify_link(link: &(dyn StdError + 'static)) -> Option<(Priority, SourceFailureKind)> {
    classify_report(link)
        .or_else(|| classify_cause(link))
        .or_else(|| link.downcast_ref::<IoError>().and_then(classify_io))
}

/// Failures the engine already reports as failures.
fn classify_report(link: &(dyn StdError + 'static)) -> Option<(Priority, SourceFailureKind)> {
    if let Some(PlayError::ItemFailed(failure)) = link.downcast_ref::<PlayError>() {
        return Some((priority_of(failure.kind), failure.kind));
    }
    if let Some(refusal) = link.downcast_ref::<LoadRefusal>() {
        return match refusal {
            LoadRefusal::Cancelled => Some((Priority::Cancelled, SourceFailureKind::Cancelled)),
            LoadRefusal::Source(failure) => classify_track_failure(failure),
            LoadRefusal::Open(_)
            | LoadRefusal::Capacity { .. }
            | LoadRefusal::NoRuntime
            | LoadRefusal::Pool(_) => None,
        };
    }
    if let Some(failure) = link.downcast_ref::<TrackFailureKind>() {
        return classify_track_failure(failure);
    }
    link.downcast_ref::<DrmError>()
        .map(|_| (Priority::Drm, SourceFailureKind::DrmKeyRefused))
}

/// The typed error enums a source fails with.
fn classify_cause(link: &(dyn StdError + 'static)) -> Option<(Priority, SourceFailureKind)> {
    if let Some(net) = link.downcast_ref::<NetError>() {
        return Some(classify_net(net));
    }
    if let Some(hls) = link.downcast_ref::<HlsError>() {
        return classify_hls(hls);
    }
    if let Some(source) = link.downcast_ref::<StreamSourceError>() {
        return classify_source(source);
    }
    if let Some(decode) = link.downcast_ref::<DecodeError>() {
        return classify_decode(decode);
    }
    if let Some(StorageError::Cancelled) = link.downcast_ref::<StorageError>() {
        return Some((Priority::Cancelled, SourceFailureKind::Cancelled));
    }
    None
}

fn classify_hls(hls: &HlsError) -> Option<(Priority, SourceFailureKind)> {
    match hls {
        HlsError::Cancelled => Some((Priority::Cancelled, SourceFailureKind::Cancelled)),
        HlsError::KeyProcessing(_) => Some((Priority::Drm, SourceFailureKind::DrmKeyRefused)),
        HlsError::PlaylistParse(_) => Some(cause(SourceFailureKind::UnsupportedMedia)),
        HlsError::VariantNotFound(_)
        | HlsError::SegmentNotFound(_)
        | HlsError::SegmentUnavailable => Some(cause(SourceFailureKind::Unavailable)),
        HlsError::Timeout(_) => Some(cause(SourceFailureKind::TransientNetwork)),
        HlsError::InvalidUrl(_) => Some(cause(SourceFailureKind::Other)),
        HlsError::Net(_)
        | HlsError::RegisteredKeyAuth { .. }
        | HlsError::Assets(_)
        | HlsError::Storage(_)
        | HlsError::WaitBudgetExceeded => None,
    }
}

fn classify_decode(decode: &DecodeError) -> Option<(Priority, SourceFailureKind)> {
    match decode {
        DecodeError::UnsupportedCodec { .. }
        | DecodeError::UnsupportedContainer { .. }
        | DecodeError::ProbeFailed
        | DecodeError::InvalidData { .. }
        | DecodeError::Parse { .. }
        | DecodeError::InvalidSampleRate { .. } => Some(cause(SourceFailureKind::UnsupportedMedia)),
        DecodeError::SeekOutOfRange { .. } => Some(cause(SourceFailureKind::UnsupportedRange)),
        DecodeError::Interrupted => Some((Priority::Cancelled, SourceFailureKind::Cancelled)),
        _ => None,
    }
}

/// An `io::ErrorKind` is all an opaque `io::Error` states about its cause.
fn classify_io(io: &IoError) -> Option<(Priority, SourceFailureKind)> {
    let kind = match io.kind() {
        ErrorKind::Interrupted => {
            return Some((Priority::Cancelled, SourceFailureKind::Cancelled));
        }
        ErrorKind::NotFound => SourceFailureKind::Unavailable,
        ErrorKind::PermissionDenied => SourceFailureKind::Forbidden,
        ErrorKind::HostUnreachable
        | ErrorKind::NetworkUnreachable
        | ErrorKind::AddrNotAvailable => SourceFailureKind::Offline,
        ErrorKind::TimedOut
        | ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::NotConnected
        | ErrorKind::BrokenPipe => SourceFailureKind::TransientNetwork,
        _ => return None,
    };
    Some((Priority::IoKind, kind))
}

fn classify_net(net: &NetError) -> (Priority, SourceFailureKind) {
    match net.cause() {
        NetError::Cancelled => (Priority::Cancelled, SourceFailureKind::Cancelled),
        NetError::Status {
            status,
            retry_after_secs,
            ..
        } => cause(http_status_kind(status.get(), *retry_after_secs)),
        NetError::NoTransport => cause(SourceFailureKind::Offline),
        NetError::Network(_) | NetError::Timeout => cause(SourceFailureKind::TransientNetwork),
        NetError::InvalidContentType(_) | NetError::Decode(_) => {
            cause(SourceFailureKind::UnsupportedMedia)
        }
        NetError::Refused(_) => cause(SourceFailureKind::Forbidden),
        _ => cause(SourceFailureKind::Other),
    }
}

fn http_status_kind(status: u16, retry_after_secs: Option<u64>) -> SourceFailureKind {
    const BAD_REQUEST: u16 = 400;
    const CLIENT_ERROR_MAX: u16 = 499;
    const FORBIDDEN: u16 = 403;
    const GONE: u16 = 410;
    const NOT_FOUND: u16 = 404;
    const RANGE_NOT_SATISFIABLE: u16 = 416;
    const REQUEST_TIMEOUT: u16 = 408;
    const SERVER_ERROR_MAX: u16 = 599;
    const SERVER_ERROR_MIN: u16 = 500;
    const TOO_MANY_REQUESTS: u16 = 429;
    const UNAVAILABLE_FOR_LEGAL_REASONS: u16 = 451;
    const UNAUTHORIZED: u16 = 401;

    match status {
        UNAUTHORIZED => SourceFailureKind::AuthExpired,
        FORBIDDEN => SourceFailureKind::Forbidden,
        NOT_FOUND | GONE | UNAVAILABLE_FOR_LEGAL_REASONS => SourceFailureKind::Unavailable,
        RANGE_NOT_SATISFIABLE => SourceFailureKind::UnsupportedRange,
        TOO_MANY_REQUESTS => SourceFailureKind::RateLimited { retry_after_secs },
        REQUEST_TIMEOUT | SERVER_ERROR_MIN..=SERVER_ERROR_MAX => {
            SourceFailureKind::TransientNetwork
        }
        BAD_REQUEST..=CLIENT_ERROR_MAX => SourceFailureKind::Unavailable,
        _ => SourceFailureKind::Other,
    }
}

fn classify_source(source: &StreamSourceError) -> Option<(Priority, SourceFailureKind)> {
    match source {
        StreamSourceError::Cancelled => Some((Priority::Cancelled, SourceFailureKind::Cancelled)),
        StreamSourceError::KeyProcessing(_) => {
            Some((Priority::Drm, SourceFailureKind::DrmKeyRefused))
        }
        StreamSourceError::PlaylistParse(_) => Some(cause(SourceFailureKind::UnsupportedMedia)),
        StreamSourceError::VariantNotFound(_)
        | StreamSourceError::SegmentNotFound(_)
        | StreamSourceError::SegmentUnavailable => Some(cause(SourceFailureKind::Unavailable)),
        StreamSourceError::Timeout(_) => Some(cause(SourceFailureKind::TransientNetwork)),
        _ => None,
    }
}

fn classify_track_failure(failure: &TrackFailureKind) -> Option<(Priority, SourceFailureKind)> {
    match failure {
        TrackFailureKind::SourceCancelled => {
            Some((Priority::Cancelled, SourceFailureKind::Cancelled))
        }
        TrackFailureKind::Decode { kind } => classify_decode_kind(*kind).map(cause),
        TrackFailureKind::RecreateFailed { .. }
        | TrackFailureKind::ChannelClosed
        | TrackFailureKind::Render => None,
    }
}

fn classify_decode_kind(kind: DecodeErrorKind) -> Option<SourceFailureKind> {
    match kind {
        DecodeErrorKind::UnsupportedCodec
        | DecodeErrorKind::UnsupportedContainer
        | DecodeErrorKind::ProbeFailed
        | DecodeErrorKind::InvalidData
        | DecodeErrorKind::Parse
        | DecodeErrorKind::InvalidSampleRate => Some(SourceFailureKind::UnsupportedMedia),
        DecodeErrorKind::SeekOutOfRange => Some(SourceFailureKind::UnsupportedRange),
        DecodeErrorKind::Interrupted => Some(SourceFailureKind::Cancelled),
        DecodeErrorKind::Refused {
            status,
            retry_after_secs,
        } => Some(http_status_kind(status, retry_after_secs)),
        DecodeErrorKind::Io
        | DecodeErrorKind::SeekFailed
        | DecodeErrorKind::BackendUnavailable
        | DecodeErrorKind::BackendStatus
        | DecodeErrorKind::Backend => None,
    }
}

const fn cause(kind: SourceFailureKind) -> (Priority, SourceFailureKind) {
    (priority_of(kind), kind)
}

const fn priority_of(kind: SourceFailureKind) -> Priority {
    match kind {
        SourceFailureKind::Cancelled => Priority::Cancelled,
        SourceFailureKind::DrmKeyRefused => Priority::Drm,
        _ => Priority::Cause,
    }
}

impl From<PlaybackFault> for SourceFailure {
    fn from(fault: PlaybackFault) -> Self {
        let kind = match fault {
            PlaybackFault::Source(failure) => {
                SourceFailureKind::classify(&failure as &(dyn StdError + 'static))
            }
            PlaybackFault::OutputRateMismatch | PlaybackFault::OutputRangeUnavailable => {
                SourceFailureKind::Other
            }
        };
        Self::new(kind, fault.to_string())
    }
}

impl From<&FileError> for SourceFailure {
    fn from(error: &FileError) -> Self {
        let kind = match error {
            FileError::Decode(_) => SourceFailureKind::UnsupportedMedia,
            FileError::Io(io) => io.cause.as_deref().map_or(SourceFailureKind::Other, |net| {
                SourceFailureKind::classify(net)
            }),
            FileError::Other(_) => SourceFailureKind::Other,
        };
        Self::new(kind, error.to_string())
    }
}

impl From<&HlsFailure> for SourceFailure {
    fn from(error: &HlsFailure) -> Self {
        let kind = match error {
            HlsFailure::Playlist(_) | HlsFailure::Codec(_) => SourceFailureKind::UnsupportedMedia,
            HlsFailure::Decryption(_) => SourceFailureKind::DrmKeyRefused,
            HlsFailure::Other(other) => other
                .cause
                .as_deref()
                .map_or(SourceFailureKind::Other, |net| {
                    SourceFailureKind::classify(net)
                }),
        };
        Self::new(kind, error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, num::NonZeroU16};

    use SourceFailureKind::*;
    use kithara_file::FileIoError;
    use kithara_hls::OtherFailure;
    use kithara_stream::AudioCodec;
    use kithara_test_utils::kithara;

    use super::*;

    type Boxed = Box<dyn StdError + Send + Sync>;

    fn status(code: u16, body: Option<&str>, retry_after_secs: Option<u64>) -> NetError {
        NetError::Status {
            status: NonZeroU16::new(code).expect("non-zero HTTP test status"),
            url: None,
            body: body.map(str::to_owned),
            retry_after_secs,
        }
    }

    fn boxed(error: impl StdError + Send + Sync + 'static) -> Boxed {
        Box::new(error)
    }

    fn kind_of(error: &(dyn StdError + 'static)) -> SourceFailureKind {
        SourceFailure::classify(error).kind
    }

    fn limited(retry_after_secs: Option<u64>) -> SourceFailureKind {
        RateLimited { retry_after_secs }
    }

    /// Every case classifies as `expected` and keeps a diagnostic.
    fn assert_kinds(cases: impl IntoIterator<Item = (Boxed, SourceFailureKind)>) {
        for (error, expected) in cases {
            let failure = SourceFailure::classify(error.as_ref());
            assert_eq!(failure.kind, expected, "{error}");
            assert!(!failure.detail.is_empty(), "{error}");
        }
    }

    #[kithara::test]
    fn http_statuses_classify_from_their_code() {
        assert_kinds([
            (boxed(status(401, None, None)), AuthExpired),
            (boxed(status(403, None, None)), Forbidden),
            (boxed(status(404, None, None)), Unavailable),
            (boxed(status(451, None, None)), Unavailable),
            (boxed(status(400, None, None)), Unavailable),
            (boxed(status(416, None, None)), UnsupportedRange),
            (boxed(status(429, None, Some(30))), limited(Some(30))),
            (boxed(status(429, None, None)), limited(None)),
            (boxed(status(408, None, None)), TransientNetwork),
            (boxed(status(503, None, Some(10))), TransientNetwork),
            (boxed(status(500, None, None)), TransientNetwork),
        ]);
    }

    #[kithara::test]
    fn other_network_errors_classify_from_their_variant() {
        assert_kinds([
            (boxed(NetError::NoTransport), Offline),
            (boxed(NetError::Timeout), TransientNetwork),
            (boxed(NetError::Network("reset".into())), TransientNetwork),
            (boxed(NetError::Decode("corrupt".into())), UnsupportedMedia),
            (boxed(NetError::Refused("cleartext".into())), Forbidden),
            (
                boxed(NetError::TooLarge {
                    bytes: 10,
                    limit: 5,
                }),
                Other,
            ),
            (boxed(NetError::Cancelled), Cancelled),
        ]);
    }

    /// A spent retry budget says nothing about the resource; what it was
    /// retrying does, delay included.
    #[kithara::test]
    fn retry_exhausted_unwraps_to_its_root_cause() {
        let spent = |source| NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(source),
        };

        assert_kinds([
            (
                boxed(spent(spent(status(401, Some("expired"), None)))),
                AuthExpired,
            ),
            (
                boxed(spent(status(429, Some("slow down"), Some(30)))),
                limited(Some(30)),
            ),
        ]);
    }

    /// Classification reads the status, never any message.
    #[kithara::test]
    fn misleading_text_does_not_alter_the_classification() {
        let error = status(
            404,
            Some("401 unauthorized, token expired, 429 too many requests"),
            None,
        );

        assert_eq!(
            SourceFailure::classify(&error),
            SourceFailure::new(Unavailable, error.to_string())
        );
        assert_eq!(
            kind_of(&IoError::other("401 unauthorized: retry after 30")),
            Other
        );
    }

    /// `io::Error`, a transparent `LoadRefusal::Open`, and
    /// `SourceError::Other` report their payload's source instead of the
    /// payload. A plain chain walk never sees the wrapped typed cause.
    #[kithara::test]
    fn wrappers_that_hide_their_payload_are_entered() {
        let open = |source| LoadRefusal::Open(DecodeError::Io { source });
        let drm = DrmError::DecryptFailed("bad key".into());
        let forbidden = status(403, None, None);

        assert_kinds([
            (boxed(IoError::other(status(401, None, None))), AuthExpired),
            (boxed(open(IoError::other(NetError::NoTransport))), Offline),
            (boxed(open(IoError::other(drm))), DrmKeyRefused),
            (boxed(StreamSourceError::other(forbidden)), Forbidden),
            (
                boxed(LoadRefusal::Open(DecodeError::UnsupportedCodec {
                    codec: AudioCodec::AacLc,
                })),
                UnsupportedMedia,
            ),
            (
                boxed(open(IoError::other(status(416, None, None)))),
                UnsupportedRange,
            ),
        ]);
    }

    #[kithara::test]
    fn drm_playlist_stream_and_storage_errors_classify_from_their_variant() {
        assert_kinds([
            (
                boxed(DrmError::KeyProcessing("rejected".into())),
                DrmKeyRefused,
            ),
            (
                boxed(HlsError::PlaylistParse("bad m3u8".into())),
                UnsupportedMedia,
            ),
            (boxed(HlsError::VariantNotFound("v0".into())), Unavailable),
            (boxed(HlsError::SegmentNotFound("s0".into())), Unavailable),
            (boxed(HlsError::SegmentUnavailable), Unavailable),
            (
                boxed(HlsError::KeyProcessing("403 key".into())),
                DrmKeyRefused,
            ),
            (boxed(HlsError::Timeout("stalled".into())), TransientNetwork),
            (boxed(HlsError::Net(status(401, None, None))), AuthExpired),
            (
                boxed(HlsError::Net(status(429, None, Some(30)))),
                limited(Some(30)),
            ),
            (
                boxed(HlsError::Net(status(503, None, Some(10)))),
                TransientNetwork,
            ),
            (
                boxed(HlsError::Net(status(500, None, None))),
                TransientNetwork,
            ),
            (
                boxed(HlsError::Net(status(408, None, None))),
                TransientNetwork,
            ),
            (boxed(HlsError::Net(NetError::Timeout)), TransientNetwork),
            (
                boxed(HlsError::Net(NetError::Network("network error".into()))),
                TransientNetwork,
            ),
            (boxed(StorageError::NotReadable), Other),
        ]);
    }

    /// Registered DRM key fetch keeps HTTP and transport faults as typed
    /// network causes. Those causes classify from the status and variant.
    /// Processor failure stays a DRM refusal.
    #[kithara::test]
    fn registered_key_fetch_transient_causes_keep_retry_metadata() {
        assert_kinds([
            (boxed(HlsError::Net(status(401, None, None))), AuthExpired),
            (boxed(HlsError::Net(status(403, None, None))), Forbidden),
            (
                boxed(HlsError::Net(status(429, None, Some(30)))),
                limited(Some(30)),
            ),
            (
                boxed(HlsError::Net(status(503, None, Some(10)))),
                TransientNetwork,
            ),
            (
                boxed(HlsError::Net(status(500, None, None))),
                TransientNetwork,
            ),
            (
                boxed(HlsError::Net(status(408, None, None))),
                TransientNetwork,
            ),
            (boxed(HlsError::Net(NetError::Timeout)), TransientNetwork),
            (
                boxed(HlsError::Net(NetError::Network("network error".into()))),
                TransientNetwork,
            ),
            (
                boxed(HlsError::KeyProcessing("key processor failed".into())),
                DrmKeyRefused,
            ),
        ]);
        let registered = HlsError::RegisteredKeyAuth {
            auth_token: true,
            cause: status(401, Some("expired"), None),
            provider: "zvuk-prod".to_owned(),
            sp_zv: false,
            status: 401,
        };
        let registered_failure = SourceFailure::classify(&registered);
        assert_eq!(registered_failure.kind, AuthExpired);
        assert_eq!(
            registered_failure.drm_auth,
            registered.registered_key_auth()
        );
        assert!(
            registered_failure
                .drm_auth
                .as_ref()
                .is_some_and(|auth| auth.provider == "zvuk-prod"
                    && auth.status == 401
                    && auth.auth_token
                    && !auth.sp_zv),
            "classified registered refusal must keep safe provider facts: {registered_failure:?}"
        );
        assert!(
            SourceFailure::classify(&HlsError::Net(status(401, None, None)))
                .drm_auth
                .is_none(),
            "HTTP 401 without registered provenance must keep a generic failure"
        );
        let wrapped = StreamSourceError::other(HlsError::RegisteredKeyAuth {
            auth_token: true,
            cause: status(403, None, None),
            provider: "zvuk-prod".to_owned(),
            sp_zv: true,
            status: 403,
        });
        let wrapped_failure = SourceFailure::classify(&wrapped);
        assert_eq!(wrapped_failure.kind, Forbidden);
        assert!(
            wrapped_failure.drm_auth.as_ref().is_some_and(|auth| {
                auth.provider == "zvuk-prod" && auth.status == 403 && auth.auth_token && auth.sp_zv
            }),
            "boxed registered refusal must keep safe provider facts: {wrapped_failure:?}"
        );
        let limited_fetch = SourceFailure::classify(&HlsError::Net(status(429, None, Some(30))));
        assert_eq!(limited_fetch.kind, limited(Some(30)));
        assert!(
            !limited_fetch.detail.contains("https://"),
            "classified detail must not invent a request URL: {}",
            limited_fetch.detail
        );
    }

    #[kithara::test]
    fn decode_errors_classify_from_their_variant() {
        let io = |kind| DecodeError::Io {
            source: IoError::new(kind, "opaque"),
        };

        assert_kinds([
            (
                boxed(DecodeError::UnsupportedCodec {
                    codec: AudioCodec::AacLc,
                }),
                UnsupportedMedia,
            ),
            (boxed(DecodeError::ProbeFailed), UnsupportedMedia),
            (
                boxed(DecodeError::InvalidData { detail: "corrupt" }),
                UnsupportedMedia,
            ),
            (
                boxed(DecodeError::parse("mp4", IoError::other("truncated"))),
                UnsupportedMedia,
            ),
            (
                boxed(DecodeError::SeekOutOfRange { detail: "past eof" }),
                UnsupportedRange,
            ),
            (boxed(io(ErrorKind::NotFound)), Unavailable),
            (boxed(io(ErrorKind::PermissionDenied)), Forbidden),
            (boxed(io(ErrorKind::HostUnreachable)), Offline),
            (boxed(io(ErrorKind::TimedOut)), TransientNetwork),
        ]);
    }

    /// Every cancellation mark reads as cancelled and outranks any other
    /// cause in the chain. So does the interruption a reader reports when its
    /// generation is retired.
    #[kithara::test]
    fn cancellation_outranks_every_other_cause() {
        assert_kinds([
            (boxed(LoadRefusal::Cancelled), Cancelled),
            (boxed(TrackFailureKind::SourceCancelled), Cancelled),
            (boxed(HlsError::Cancelled), Cancelled),
            (boxed(StorageError::Cancelled), Cancelled),
            (boxed(DecodeError::Interrupted), Cancelled),
            (
                boxed(IoError::new(
                    ErrorKind::Interrupted,
                    status(401, None, None),
                )),
                Cancelled,
            ),
        ]);
    }

    /// A deck fault and a protocol failure carry no chain to walk.
    #[kithara::test]
    fn faults_and_protocol_failures_classify_without_a_chain() {
        let decode = |kind| PlaybackFault::Source(TrackFailureKind::Decode { kind });
        for (fault, expected) in [
            (decode(DecodeErrorKind::InvalidData), UnsupportedMedia),
            (decode(DecodeErrorKind::SeekOutOfRange), UnsupportedRange),
            (decode(DecodeErrorKind::Io), Other),
            (
                decode(DecodeErrorKind::Refused {
                    status: 401,
                    retry_after_secs: None,
                }),
                AuthExpired,
            ),
            (
                decode(DecodeErrorKind::Refused {
                    status: 429,
                    retry_after_secs: Some(30),
                }),
                limited(Some(30)),
            ),
            (PlaybackFault::OutputRateMismatch, Other),
        ] {
            let failure = SourceFailure::from(fault);
            assert_eq!(failure.kind, expected, "{fault}");
            assert_eq!(failure.detail, fault.to_string());
        }
        let decode = SourceFailure::from(&FileError::Decode("bad frame".into()));
        assert_eq!(decode.kind, UnsupportedMedia);
        assert_eq!(
            SourceFailure::from(&HlsFailure::Decryption("key refused".into())).kind,
            DrmKeyRefused
        );
        assert_eq!(
            SourceFailure::from(&HlsFailure::Playlist("bad tag".to_owned())).kind,
            UnsupportedMedia
        );
    }

    /// A file I/O failure classifies from the typed network cause it keeps,
    /// `Retry-After` included; its reason text never names the kind.
    #[kithara::test]
    fn a_file_io_failure_classifies_from_its_typed_cause() {
        for (cause, expected) in [
            (status(401, None, None), AuthExpired),
            (
                status(429, None, Some(30)),
                RateLimited {
                    retry_after_secs: Some(30),
                },
            ),
        ] {
            let failure = SourceFailure::from(&FileError::Io(FileIoError::net(
                "server rejected request",
                cause,
            )));
            assert_eq!(failure.kind, expected, "{failure:?}");
            assert_eq!(failure.detail, "io: server rejected request");
        }
        assert_eq!(
            SourceFailure::from(&FileError::Io(FileIoError::from("disk full"))).kind,
            Other
        );
    }

    /// A refused HLS segment classifies from the typed network cause its
    /// settlement keeps, matching any refused fetch. Without a cause, it stays
    /// unclassified.
    #[kithara::test]
    fn an_hls_fetch_failure_classifies_from_its_typed_cause() {
        for (cause, expected) in [
            (status(401, None, None), AuthExpired),
            (
                status(429, None, Some(30)),
                RateLimited {
                    retry_after_secs: Some(30),
                },
            ),
        ] {
            let failure = SourceFailure::from(&HlsFailure::Other(OtherFailure::net(
                "segment fetch failed",
                cause,
            )));
            assert_eq!(failure.kind, expected, "{failure:?}");
            assert_eq!(failure.detail, "other: segment fetch failed");
        }
        assert_eq!(
            SourceFailure::from(&HlsFailure::Other(OtherFailure::from(
                "playlist unreachable".to_owned()
            )))
            .kind,
            Other
        );
    }

    /// A failure the engine already classified keeps its kind and its detail
    /// when the error carrying it is classified again.
    #[kithara::test]
    fn a_classified_failure_in_the_chain_is_returned_as_it_is() {
        let first = SourceFailure::new(limited(Some(60)), "HTTP 429");

        assert_eq!(
            SourceFailure::classify(&PlayError::ItemFailed(first.clone())),
            first
        );
        assert_eq!(kind_of(&PlayError::ItemFailed(first)), limited(Some(60)));
    }

    /// The network cause behind a load error, through the wrappers that hide
    /// it from `source()`.
    #[kithara::test]
    fn net_cause_is_found_through_the_wrappers() {
        // `NetError` compares by no field, so its status is read instead.
        let is_refusal = |found: Option<&NetError>| matches!(found, Some(NetError::Status { status, .. }) if status.get() == 503);
        let net = status(503, None, None);

        assert!(is_refusal(find_net_cause(&IoError::other(net.clone()))));
        assert!(is_refusal(find_net_cause(&StreamSourceError::other(net))));
        assert!(find_net_cause(&DecodeError::ProbeFailed).is_none());
    }

    /// The walk is bounded, so a chain longer than the limit (or one that
    /// loops) ends instead of being followed forever.
    #[kithara::test]
    fn a_cause_buried_past_the_chain_limit_is_not_reached() {
        let buried = |wrappers: usize| {
            (0..wrappers).fold(IoError::other(status(401, None, None)), |inner, _| {
                IoError::other(inner)
            })
        };

        assert_eq!(
            kind_of(&buried(consts::SOURCE_FAILURE_CHAIN_DEPTH - 2)),
            AuthExpired
        );
        assert_eq!(
            kind_of(&buried(consts::SOURCE_FAILURE_CHAIN_DEPTH + 2)),
            Other
        );
    }
}
