use kithara_test_utils::kithara;

use super::*;

#[kithara::test]
fn credential_filter_is_case_insensitive_and_preserves_other_headers() {
    let mut headers = kithara_net::Headers::default();
    for name in ["aUtHoRiZaTiOn", "Proxy-AUTHORIZATION", "CoOkIe"] {
        headers.insert(name, "source-only");
    }
    headers.insert("x-request-id", "retained");
    let filtered = without_credentials(&headers);
    assert_eq!(filtered.iter().count(), 1);
    assert_eq!(filtered.get("x-request-id"), Some("retained"));
}

#[kithara::test]
#[case(Some("Application/X-MpegURL; charset=utf-8"), HeaderClass::Hls)]
#[case(Some(" audio/x-mpegurl "), HeaderClass::Hls)]
#[case(Some("audio/mpeg"), HeaderClass::File)]
#[case(Some("video/mp4"), HeaderClass::File)]
#[case(Some("application/ogg"), HeaderClass::File)]
#[case(Some("application/flac"), HeaderClass::File)]
#[case(Some("text/plain; charset=utf-8"), HeaderClass::InspectBody)]
#[case(Some("binary/octet-stream"), HeaderClass::InspectBody)]
#[case(None, HeaderClass::InspectBody)]
fn media_type_classification(#[case] mime: Option<&str>, #[case] expected: HeaderClass) {
    assert_eq!(classify_headers(mime), expected);
}

#[kithara::test]
#[case(b"#EXTM3U".as_slice(), true)]
#[case(b"\xef\xbb\xbf \r\n#EXTM3U".as_slice(), true)]
#[case(b" \t\n#EXTM3U".as_slice(), true)]
#[case(b"#EXT".as_slice(), false)]
#[case(b"ID3".as_slice(), false)]
fn playlist_marker_classification(#[case] bytes: &[u8], #[case] expected: bool) {
    assert_eq!(playlist_start(bytes).starts_with(b"#EXTM3U"), expected);
}

/// A drive letter parses as a URL scheme.
/// Reading a Windows path as a URL first made an unkeyable remote source.
#[kithara::test(native, platform = windows)]
fn a_drive_letter_path_is_a_local_file() {
    assert_eq!(
        ResourceSrc::parse(r"C:\Music\song.mp3").expect("absolute Windows path"),
        ResourceSrc::Path(PathBuf::from(r"C:\Music\song.mp3"))
    );
}

fn source_tag(source: &SourceType) -> &'static str {
    match source {
        SourceType::LocalFile(_) => "local",
        SourceType::RemoteFile(_) => "remote",
        SourceType::HlsStream(_) => "hls",
    }
}

#[kithara::test]
#[case(ResourceSrc::Path(PathBuf::from("/tmp/song.mp3")), "local")]
#[case(
    ResourceSrc::Url(Url::parse("https://example.com/song.mp3").expect("BUG: valid URL")),
    "remote"
)]
fn detect_file_sources(#[case] src: ResourceSrc, #[case] expected: &str) {
    let detected = SourceType::detect(&src).expect("BUG: source must be detected");
    assert_eq!(source_tag(&detected), expected);
}

#[kithara::test]
#[case("https://example.com/playlist.m3u8")]
#[case("https://example.com/live/index.m3u8")]
#[case("https://example.com/live/INDEX.M3U8?token=test")]
fn detect_hls_url(#[case] url: &str) {
    let src = ResourceSrc::Url(Url::parse(url).expect("BUG: valid URL"));
    let detected = SourceType::detect(&src).expect("BUG: source must be detected");
    assert_eq!(source_tag(&detected), "hls");
}

#[kithara::test]
fn detect_invalid_relative_path() {
    let src = ResourceSrc::Path(PathBuf::from("relative/path.mp3"));
    let result = SourceType::detect(&src);
    assert_eq!(
        source_tag(&result.expect("BUG: relative path must map to local")),
        "local"
    );
}
#[kithara::test]
fn probe_failure_keeps_its_typed_network_cause() {
    let error = network_error(NetError::Timeout);
    let reported = file_io_error(&error);
    assert!(matches!(reported.cause.as_deref(), Some(NetError::Timeout)));
}

#[kithara::test]
fn invalid_probe_data_does_not_invent_a_network_cause() {
    let error = ResolveError::InvalidData {
        detail: "entry playlist exceeds byte limit",
    };
    let reported = file_io_error(&error);
    assert!(reported.cause.is_none());
    assert_eq!(reported.message, error.to_string());
}
