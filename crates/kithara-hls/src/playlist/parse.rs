use std::{borrow::Cow, ops::Range, str};

use hls_m3u8::{
    Decryptable, MasterPlaylist as HlsMasterPlaylist, MediaPlaylist as HlsMediaPlaylist,
    tags::VariantStream as HlsVariantStreamTag,
    types::{DecryptionKey as HlsDecryptionKey, EncryptionMethod as HlsEncryptionMethod},
};
use kithara_abr::{VariantDuration, VariantIndex, VariantInfo};
use kithara_platform::{time::Duration, traits::FromWithParams};
use kithara_stream::{AudioCodec, ContainerFormat};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

use crate::{HlsResult, consts};

/// Cap error messages to avoid dumping binary data into logs.
fn truncate_error(msg: &str) -> String {
    const MAX_LEN: usize = 200;
    if msg.len() <= MAX_LEN {
        return msg.to_string();
    }
    let truncated = &msg[..msg.floor_char_boundary(MAX_LEN)];
    format!("{truncated}… ({} bytes total)", msg.len())
}

fn program_date_colon(line: &str) -> Option<usize> {
    let line = line.trim_end_matches(['\r', '\n']);
    line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:")?;
    let bytes = line.as_bytes();
    let offset = bytes.len().checked_sub(5)?;
    (matches!(bytes[offset], b'+' | b'-') && bytes[offset + 1..].iter().all(u8::is_ascii_digit))
        .then_some(bytes.len() - 2)
}

fn canonical_program_dates(input: &str) -> Cow<'_, str> {
    if !input.lines().any(|line| program_date_colon(line).is_some()) {
        return Cow::Borrowed(input);
    }
    let mut output = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        if let Some(colon) = program_date_colon(line) {
            output.push_str(&line[..colon]);
            output.push(':');
            output.push_str(&line[colon..]);
        } else {
            output.push_str(line);
        }
    }
    Cow::Owned(output)
}

/// Rejects an attribute list whose quoted strings are not well formed. A
/// quoted string opens a value and closes before the next attribute; the
/// parser behind [`parse_master_playlist`] and [`parse_media_playlist`]
/// panics on a quote it cannot pair, and a playlist comes from a server.
fn check_quoted_strings(input: &str) -> HlsResult<()> {
    /// Tags whose payload is an attribute list (RFC 8216, section 4.2).
    const ATTRIBUTE_LIST_TAGS: [&str; 9] = [
        "#EXT-X-KEY:",
        "#EXT-X-MAP:",
        "#EXT-X-DATERANGE:",
        "#EXT-X-MEDIA:",
        "#EXT-X-STREAM-INF:",
        "#EXT-X-I-FRAME-STREAM-INF:",
        "#EXT-X-SESSION-DATA:",
        "#EXT-X-SESSION-KEY:",
        "#EXT-X-START:",
    ];
    for line in input.lines().map(str::trim) {
        let Some(attributes) = ATTRIBUTE_LIST_TAGS
            .iter()
            .find_map(|tag| line.strip_prefix(tag))
        else {
            continue;
        };
        if !quoted_strings_are_well_formed(attributes) {
            return Err(crate::HlsError::PlaylistParse(truncate_error(&format!(
                "malformed quoted string in `{line}`"
            ))));
        }
    }
    Ok(())
}

fn quoted_strings_are_well_formed(attributes: &str) -> bool {
    let mut value_starts = false;
    let mut quoted = false;
    let mut closed = false;
    for c in attributes.chars() {
        if quoted {
            if c == '"' {
                quoted = false;
                closed = true;
            }
            continue;
        }
        match c {
            ',' => {
                value_starts = false;
                closed = false;
            }
            c if c.is_whitespace() => {}
            _ if closed => return false,
            '=' => value_starts = true,
            '"' if value_starts => quoted = true,
            '"' => return false,
            _ => value_starts = false,
        }
    }
    !quoted
}

/// Identifies a variant within a parsed master playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VariantId(pub usize);

/// Codec/container information extracted from playlist attributes (best-effort).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecInfo {
    /// Parsed audio codec from the CODECS string.
    pub audio_codec: Option<AudioCodec>,
    /// The raw `CODECS="..."` string from the playlist.
    pub codecs: Option<String>,
    /// A best-effort guess at the container format.
    pub container: Option<ContainerFormat>,
}

/// Supported HLS encryption methods (as parsed from playlists).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncryptionMethod {
    /// AES-128 CBC encryption of the whole segment.
    Aes128,
    /// Sample-based AES encryption.
    SampleAes,
    /// Any other method, stored as a raw string.
    Other(String),
}

/// A parsed `#EXT-X-KEY` (playlist-level metadata).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// The encryption method to be used.
    pub method: EncryptionMethod,
    /// The initialization vector (IV), if specified.
    pub iv: Option<[u8; consts::IV_LEN]>,
    /// The URI of the encryption key. Can be relative to the playlist.
    pub uri: Option<String>,
}

/// The effective encryption key for a specific segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentKey {
    /// The encryption method that applies to this segment.
    pub method: EncryptionMethod,
    /// Full key information (if available).
    pub key_info: Option<KeyInfo>,
}

/// Parsed master playlist.
#[derive(Debug, Clone)]
pub struct ParsedMaster {
    /// List of available variants (renditions).
    pub variants: Vec<VariantStream>,
}

/// One variant stream entry from a master playlist.
#[derive(Debug, Clone)]
pub struct VariantStream {
    /// Optional advertised bandwidth in bits per second.
    pub bandwidth: Option<u64>,
    /// Codec and format information for this variant.
    pub codec: Option<CodecInfo>,
    /// Optional human-readable name.
    pub name: Option<String>,
    /// Absolute or relative URL of the media playlist for this variant.
    pub uri: String,
    /// Variant identifier (stable for this parsed master playlist).
    pub id: VariantId,
}

/// Parsed init segment information (for fMP4 streams).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitSegment {
    /// Optional encryption information effective for this init segment.
    pub key: Option<SegmentKey>,
    /// URL of the initialization segment (absolute or relative to playlist URI).
    pub uri: String,
}

/// Parsed media playlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPlaylist {
    /// Whether ENDLIST closes the media timeline.
    pub has_end_list: bool,
    /// Maximum segment duration advertised by the producer.
    pub target_duration: Duration,
    /// Container format detected from segment/init URIs.
    pub detected_container: Option<ContainerFormat>,
    /// Optional initialization segment (for fMP4 streams).
    pub init_segment: Option<InitSegment>,
    /// Absolute URL of the media playlist itself (the `.m3u8`).
    pub url: Url,
    /// List of segments in the order they appear.
    pub segments: Vec<MediaSegment>,
}

/// One media segment entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSegment {
    /// Absolute first-sample timestamp advertised by the producer.
    pub program_date_time: Option<OffsetDateTime>,
    /// Duration of the segment if known.
    pub duration: Duration,
    /// Resource byte range from `#EXT-X-BYTERANGE`.
    pub byte_range: Option<Range<u64>>,
    /// Optional encryption information effective for this segment.
    pub key: Option<SegmentKey>,
    /// URL of the segment (absolute or relative to playlist URI).
    pub uri: String,
    /// Sequence number of the segment (media-sequence + index in playlist).
    pub sequence: u64,
}

/// Detect container format from URI extension.
fn detect_container_from_uri(uri: &str) -> Option<ContainerFormat> {
    let path = uri.split('?').next().unwrap_or(uri);
    let ext = path.rsplit('.').next()?.to_lowercase();

    match ext.as_str() {
        "aac" | "adts" => Some(ContainerFormat::Adts),
        "ts" | "m2ts" => Some(ContainerFormat::MpegTs),
        "mp4" | "m4s" | "m4a" | "m4v" => Some(ContainerFormat::Fmp4),
        "wav" => Some(ContainerFormat::Wav),
        _ => None,
    }
}

/// Container inferred from a CODECS attribute string. HLS / RFC 6381
/// have no standard fourcc for raw RIFF WAV, so the recognised tokens
/// here are deliberately conservative — `wav` / `pcm` / `lpcm` cover
/// internal byte-continuity fixtures that ship PCM payloads under
/// arbitrary URI extensions.
fn detect_container_from_codecs(codecs: &str) -> Option<ContainerFormat> {
    let normalised = codecs.to_lowercase();
    normalised
        .split(',')
        .map(|c| c.trim().trim_matches('"'))
        .find_map(|token| match token {
            "wav" | "pcm" | "lpcm" => Some(ContainerFormat::Wav),
            _ => None,
        })
}

/// Parses a master playlist (M3U8) into [`ParsedMaster`].
///
/// # Errors
/// Returns an error when UTF-8 decoding or playlist parsing fails.
pub fn parse_master_playlist(data: &[u8]) -> HlsResult<ParsedMaster> {
    let input = str::from_utf8(data).map_err(|e| crate::HlsError::PlaylistParse(e.to_string()))?;
    check_quoted_strings(input)?;
    let hls_master = HlsMasterPlaylist::try_from(input)
        .map_err(|e| crate::HlsError::PlaylistParse(truncate_error(&e.to_string())))?
        .into_owned();

    let variants = hls_master
        .variant_streams
        .iter()
        .enumerate()
        .map(|(index, vs)| {
            let (uri, bandwidth, codecs_str) = match vs {
                HlsVariantStreamTag::ExtXStreamInf {
                    uri, stream_data, ..
                }
                | HlsVariantStreamTag::ExtXIFrame { uri, stream_data } => {
                    let bw = stream_data.bandwidth();
                    let codecs = stream_data.codecs().map(ToString::to_string);
                    (uri.to_string(), Some(bw), codecs)
                }
            };

            let codec = codecs_str.map(|c| {
                let audio_codec = c
                    .split(',')
                    .map(str::trim)
                    .map(|codec| codec.trim_matches('"'))
                    .find_map(AudioCodec::parse_hls_codec);

                let container =
                    detect_container_from_codecs(&c).or_else(|| detect_container_from_uri(&uri));

                CodecInfo {
                    audio_codec,
                    container,
                    codecs: Some(c),
                }
            });

            VariantStream {
                uri,
                bandwidth,
                codec,
                id: VariantId(index),
                name: None,
            }
        })
        .collect();

    Ok(ParsedMaster { variants })
}

/// Parses a media playlist (M3U8) into [`MediaPlaylist`]. `url` is the
/// absolute URL the playlist was fetched from; it is stored on the
/// returned [`MediaPlaylist`] so downstream consumers do not have to
/// keep it in a side channel.
///
/// # Errors
/// Returns an error when UTF-8 decoding or playlist parsing fails.
pub fn parse_media_playlist(url: Url, data: &[u8]) -> HlsResult<MediaPlaylist> {
    fn map_encryption_method(m: HlsEncryptionMethod) -> EncryptionMethod {
        match m {
            HlsEncryptionMethod::Aes128 => EncryptionMethod::Aes128,
            HlsEncryptionMethod::SampleAes => EncryptionMethod::SampleAes,
            other => EncryptionMethod::Other(other.to_string()),
        }
    }

    fn keyinfo_from_decryption_key(k: &HlsDecryptionKey<'_>) -> Option<KeyInfo> {
        let method = map_encryption_method(k.method);

        let uri = k.uri().trim();
        if uri.is_empty() {
            return None;
        }

        Some(KeyInfo {
            method,
            uri: Some(uri.to_string()),
            iv: k.iv.to_slice(),
        })
    }

    let input = str::from_utf8(data).map_err(|e| crate::HlsError::PlaylistParse(e.to_string()))?;
    check_quoted_strings(input)?;
    let input = canonical_program_dates(input);
    let hls_media = HlsMediaPlaylist::try_from(input.as_ref())
        .map_err(|e| crate::HlsError::PlaylistParse(truncate_error(&e.to_string())))?
        .into_owned();
    if !hls_media.has_end_list && hls_media.target_duration.is_zero() {
        return Err(crate::HlsError::PlaylistParse(
            "live playlists require a positive target duration".into(),
        ));
    }

    let media_sequence = hls_media.media_sequence as u64;

    let init_key_fallback: Option<KeyInfo> = hls_media
        .segments
        .values()
        .find_map(|seg| seg.keys().first().copied())
        .and_then(keyinfo_from_decryption_key);

    let segments: Vec<MediaSegment> = hls_media
        .segments
        .iter()
        .enumerate()
        .map(|(index, (_idx, seg))| {
            let seg_key: Option<SegmentKey> = seg
                .keys()
                .first()
                .copied()
                .and_then(keyinfo_from_decryption_key)
                .map(|ki| SegmentKey {
                    method: ki.method.clone(),
                    key_info: Some(ki),
                });

            Ok(MediaSegment {
                program_date_time: seg
                    .program_date_time
                    .as_ref()
                    .map(|date| {
                        OffsetDateTime::parse(&date.date_time, &Rfc3339)
                            .map_err(|error| crate::HlsError::PlaylistParse(error.to_string()))
                    })
                    .transpose()?,
                sequence: media_sequence + index as u64,
                uri: seg.uri().to_string(),
                duration: seg.duration.duration(),
                key: seg_key,
                byte_range: seg
                    .byte_range
                    .as_ref()
                    .map(|range| (range.end() - range.len()) as u64..range.end() as u64),
            })
        })
        .collect::<HlsResult<_>>()?;

    let init_segment = hls_media.segments.iter().find_map(|(_, seg)| {
        seg.map.as_ref().map(|m| {
            let map_key: Option<SegmentKey> = m
                .keys()
                .first()
                .copied()
                .and_then(keyinfo_from_decryption_key)
                .or_else(|| init_key_fallback.clone())
                .map(|ki| SegmentKey {
                    method: ki.method.clone(),
                    key_info: Some(ki),
                });

            InitSegment {
                uri: m.uri().to_string(),
                key: map_key,
            }
        })
    });

    let detected_container = init_segment
        .as_ref()
        .and_then(|init| detect_container_from_uri(&init.uri))
        .or_else(|| {
            segments
                .first()
                .and_then(|seg| detect_container_from_uri(&seg.uri))
        });

    Ok(MediaPlaylist {
        has_end_list: hls_media.has_end_list,
        target_duration: hls_media.target_duration,
        detected_container,
        init_segment,
        url,
        segments,
    })
}

/// Extract ABR variant metadata from a parsed master playlist plus its
/// per-variant media playlists.
impl FromWithParams<&ParsedMaster, &[MediaPlaylist]> for Vec<VariantInfo> {
    /// `media_playlists` must align with `master.variants` by index. Each
    /// produced [`VariantInfo`] carries duration shape derived from the
    /// matching media playlist's segments — `Segmented(per-segment)` when
    /// segments are present, otherwise `Unknown`.
    fn build(master: &ParsedMaster, media_playlists: &[MediaPlaylist]) -> Self {
        master
            .variants
            .iter()
            .enumerate()
            .map(|(idx, v)| {
                let duration =
                    media_playlists
                        .get(idx)
                        .map_or(VariantDuration::Unknown, |playlist| {
                            if !playlist.has_end_list || playlist.segments.is_empty() {
                                VariantDuration::Unknown
                            } else {
                                VariantDuration::Segmented(
                                    playlist.segments.iter().map(|s| s.duration).collect(),
                                )
                            }
                        });
                VariantInfo {
                    duration,
                    variant_index: VariantIndex::new(v.id.0),
                    bandwidth_bps: v.bandwidth,
                    name: v.name.clone(),
                    codecs: v.codec.as_ref().and_then(|c| c.codecs.clone()),
                    container: v
                        .codec
                        .as_ref()
                        .and_then(|c| c.container)
                        .map(|fmt| format!("{fmt:?}")),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::HlsError;

    #[kithara::test]
    #[case::before_epoch("1969-12-31T23:59:59.125Z", -875_000_000)]
    #[case::nanoseconds("1970-01-01T00:00:00.123456789Z", 123_456_789)]
    #[case::basic_offset("1970-01-01T03:00:00+0300", 0)]
    #[case::extended_offset("1969-12-31T21:00:00-03:00", 0)]
    fn program_dates_preserve_the_instant_and_precision(#[case] date: &str, #[case] nanos: i64) {
        let body = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PROGRAM-DATE-TIME:{date}\n#EXTINF:1,\na.ts\n"
        );
        let playlist = parse_media_playlist(
            Url::parse("https://example.com/radio.m3u8").expect("URL"),
            body.as_bytes(),
        )
        .expect("dated playlist");
        assert_eq!(
            playlist.segments[0]
                .program_date_time
                .expect("program date")
                .unix_timestamp_nanos(),
            i128::from(nanos)
        );
    }

    #[kithara::test]
    fn test_variant_id_creation() {
        assert_eq!(VariantId(42).0, 42);
    }

    #[kithara::test]
    fn test_parse_simple_master_playlist() {
        let simple_master_playlist_data = consts::SIMPLE_MASTER_PLAYLIST;
        let result = parse_master_playlist(simple_master_playlist_data);
        assert!(
            result.is_ok(),
            "Failed to parse master playlist: {:?}",
            result.err()
        );

        let master = result.unwrap();
        assert_eq!(master.variants.len(), 2);

        assert_eq!(master.variants[0].id.0, 0);
        assert_eq!(master.variants[0].uri, "audio.m3u8");
        assert_eq!(master.variants[0].bandwidth, Some(1000000));

        assert_eq!(master.variants[1].id.0, 1);
        assert_eq!(master.variants[1].uri, "audio_high.m3u8");
        assert_eq!(master.variants[1].bandwidth, Some(2000000));
    }

    #[kithara::test]
    fn test_parse_simple_media_playlist() {
        let simple_media_playlist_data = consts::SIMPLE_MEDIA_PLAYLIST;
        let url: Url = "http://example.com/v0.m3u8".parse().expect("test url");
        let result = parse_media_playlist(url, simple_media_playlist_data);
        assert!(
            result.is_ok(),
            "Failed to parse media playlist: {:?}",
            result.err()
        );

        let media = result.unwrap();
        assert_eq!(media.segments.len(), 2);

        assert_eq!(media.segments[0].uri, "segment0.ts");
        assert_eq!(media.segments[0].sequence, 0);

        assert_eq!(media.segments[1].uri, "segment1.ts");
        assert_eq!(media.segments[1].sequence, 1);
    }

    #[kithara::test]
    fn open_playlist_requires_a_positive_refresh_interval() {
        let url = Url::parse("https://example.com/radio.m3u8").expect("URL");
        let result = parse_media_playlist(
            url,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:0\n#EXTINF:0.1,\ns0.aac\n",
        );
        assert!(
            matches!(result, Err(HlsError::PlaylistParse(message)) if message == "live playlists require a positive target duration")
        );
    }

    #[kithara::test]
    fn test_parse_live_media_playlist_offsets_sequence() {
        let url: Url = "http://example.com/v0.m3u8".parse().expect("test url");
        let media = parse_media_playlist(url, consts::LIVE_MEDIA_PLAYLIST_SEQUENCE_100)
            .expect("parse live media playlist");

        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].sequence, 100);
        assert_eq!(media.segments[1].sequence, 101);
    }

    #[kithara::test]
    fn test_parse_media_playlist_with_init_segment() {
        let media_playlist_with_init_data = consts::MEDIA_PLAYLIST_WITH_INIT;
        let url: Url = "http://example.com/v0.m3u8".parse().expect("test url");
        let result = parse_media_playlist(url, media_playlist_with_init_data);
        assert!(
            result.is_ok(),
            "Failed to parse media playlist with init: {:?}",
            result.err()
        );

        let media = result.unwrap();
        assert_eq!(media.segments.len(), 1);
        assert!(media.init_segment.is_some());

        let init = media.init_segment.unwrap();
        assert_eq!(init.uri, "init.mp4");
    }

    #[kithara::test]
    fn test_parse_media_playlist_detects_later_init_map_container() {
        let url: Url = "http://example.com/v0.m3u8".parse().expect("test url");
        let media = parse_media_playlist(url, consts::MEDIA_PLAYLIST_WITH_LATER_INIT_MAP)
            .expect("playlist parses");

        let init = media.init_segment.expect("init segment");
        assert_eq!(init.uri, "init.mp4");
        assert_eq!(media.detected_container, Some(ContainerFormat::Fmp4));
    }

    #[kithara::test]
    fn test_container_from_uri_covers_every_served_extension() {
        for uri in ["seg/0.aac", "seg/0.adts", "https://host/live/7.AAC?token=x"] {
            assert_eq!(
                detect_container_from_uri(uri),
                Some(ContainerFormat::Adts),
                "packed audio is what a live origin serves: {uri}"
            );
        }

        assert_eq!(
            detect_container_from_uri("segment0.ts"),
            Some(ContainerFormat::MpegTs)
        );
        assert_eq!(
            detect_container_from_uri("init.mp4"),
            Some(ContainerFormat::Fmp4)
        );
        assert_eq!(
            detect_container_from_uri("chunk.m4s"),
            Some(ContainerFormat::Fmp4)
        );
        assert_eq!(
            detect_container_from_uri("pcm.wav"),
            Some(ContainerFormat::Wav)
        );
        assert_eq!(detect_container_from_uri("opaque.bin"), None);
    }

    #[kithara::test]
    fn test_parse_invalid_playlist() {
        let invalid_playlist_data = consts::INVALID_PLAYLIST;
        let result = parse_master_playlist(invalid_playlist_data);
        assert!(result.is_err(), "Should fail to parse invalid playlist");

        if let Err(HlsError::PlaylistParse(_)) = result {
        } else {
            panic!("Expected PlaylistParse error, got: {:?}", result);
        }
    }

    /// A server's playlist is untrusted: a quoted string it never closes is
    /// a parse error, not a crash.
    #[kithara::test]
    fn an_unclosed_quoted_string_is_a_parse_error() {
        assert!(matches!(
            parse_master_playlist(consts::MASTER_PLAYLIST_WITH_UNCLOSED_QUOTE),
            Err(HlsError::PlaylistParse(_))
        ));
        let url = Url::parse("http://example.com/media.m3u8").unwrap();
        assert!(matches!(
            parse_media_playlist(url, consts::MEDIA_PLAYLIST_WITH_UNCLOSED_QUOTE),
            Err(HlsError::PlaylistParse(_))
        ));
    }

    #[kithara::test]
    fn test_empty_master_playlist() {
        let empty_master_playlist_data = consts::EMPTY_MASTER_PLAYLIST;
        let result = parse_master_playlist(empty_master_playlist_data);
        assert!(result.is_ok(), "Empty master playlist should parse");

        let master = result.unwrap();
        assert_eq!(master.variants.len(), 0);
    }

    #[kithara::test]
    fn test_master_playlist_with_codec_info() {
        let master_playlist_with_codec_data = consts::MASTER_PLAYLIST_WITH_CODEC;
        let result = parse_master_playlist(master_playlist_with_codec_data);
        assert!(result.is_ok());

        let master = result.unwrap();
        assert_eq!(master.variants.len(), 1);

        let variant = &master.variants[0];
        assert!(variant.codec.is_some());

        let codec = variant.codec.as_ref().unwrap();
        let codecs_str = codec.codecs.as_deref().unwrap_or("");
        assert!(codecs_str.contains("mp4a.40.2"));
        assert!(codecs_str.contains("avc1.64001f"));
        assert_eq!(codec.audio_codec, Some(AudioCodec::AacLc));
    }

    #[kithara::test]
    fn test_master_playlist_with_mixed_case_flac_codec() {
        let master_playlist_with_mixed_case_flac_codec_data =
            consts::MASTER_PLAYLIST_WITH_MIXED_CASE_FLAC_CODEC;
        let result = parse_master_playlist(master_playlist_with_mixed_case_flac_codec_data);
        assert!(result.is_ok());

        let master = result.unwrap();
        assert_eq!(master.variants.len(), 1);

        let variant = &master.variants[0];
        let codec = variant.codec.as_ref().expect("codec info");
        assert_eq!(codec.audio_codec, Some(AudioCodec::Flac));
    }

    #[kithara::test]
    #[case(HlsError::PlaylistParse("test error".to_string()), "test error")]
    #[case(HlsError::VariantNotFound("variant 0".to_string()), "variant 0")]
    #[case(HlsError::InvalidUrl("bad url".to_string()), "bad url")]
    fn test_error_types(#[case] error: HlsError, #[case] expected_substring: &str) {
        let error_str = error.to_string();
        assert!(
            error_str.contains(expected_substring),
            "Error string '{}' should contain '{}'",
            error_str,
            expected_substring
        );
    }

    #[kithara::test]
    #[case(0u32, "test.m3u8", Some(1000000), Some("Test Variant".to_string()))]
    #[case(1u32, "audio.m3u8", Some(2000000), None)]
    #[case(2u32, "video.m3u8", None, Some("Video Only".to_string()))]
    fn test_playlist_struct_debug_variant(
        #[case] id: u32,
        #[case] uri: &str,
        #[case] bandwidth: Option<u64>,
        #[case] name: Option<String>,
    ) {
        let variant = VariantStream {
            bandwidth,
            id: VariantId(id as usize),
            uri: uri.to_string(),
            name: name.clone(),
            codec: None,
        };

        let debug_output = format!("{:?}", variant);
        assert!(debug_output.contains("VariantStream"));
        assert!(debug_output.contains(uri));

        if let Some(name_str) = name {
            assert!(debug_output.contains(&name_str));
        }
    }

    #[kithara::test]
    #[case(0u64, "segment.ts", 4.0)]
    #[case(1u64, "segment1.m4s", 6.0)]
    #[case(2u64, "chunk.ts", 2.5)]
    fn test_playlist_struct_debug_segment(
        #[case] sequence: u64,
        #[case] uri: &str,
        #[case] duration_secs: f64,
    ) {
        let segment = MediaSegment {
            program_date_time: None,
            sequence,
            uri: uri.to_string(),
            duration: Duration::from_secs_f64(duration_secs),
            byte_range: None,
            key: None,
        };

        let debug_output = format!("{:?}", segment);
        assert!(debug_output.contains("MediaSegment"));
        assert!(debug_output.contains(uri));
    }

    #[kithara::test]
    #[case(
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nlow.m3u8",
        1
    )]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-STREAM-INF:BANDWIDTH=1000000\nmid.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nhigh.m3u8", 2)]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:6", 0)]
    fn test_master_playlist_variant_count(#[case] data: &[u8], #[case] expected_count: usize) {
        let result = parse_master_playlist(data);
        assert!(
            result.is_ok(),
            "Failed to parse playlist: {:?}",
            result.err()
        );

        let master = result.unwrap();
        assert_eq!(master.variants.len(), expected_count);
    }

    #[kithara::test]
    #[case(
        b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg1.ts\n#EXT-X-ENDLIST",
        1
    )]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg1.ts\n#EXTINF:4.0,\nseg2.ts", 2)]
    #[case(b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nseg1.ts\n#EXTINF:4.0,\nseg2.ts\n#EXTINF:4.0,\nseg3.ts\n#EXT-X-ENDLIST", 3)]
    fn test_media_playlist_segment_count(#[case] data: &[u8], #[case] expected_segments: usize) {
        let url: Url = "http://example.com/v0.m3u8".parse().expect("test url");
        let result = parse_media_playlist(url, data);
        assert!(
            result.is_ok(),
            "Failed to parse playlist: {:?}",
            result.err()
        );

        let media = result.unwrap();
        assert_eq!(media.segments.len(), expected_segments);
    }

    #[kithara::test]
    #[case::live(false)]
    #[case::vod(true)]
    fn variant_duration_is_known_only_after_endlist(#[case] complete: bool) {
        let master = parse_master_playlist(
            b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n",
        )
        .expect("master");
        let mut body = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\ns0.aac\n".to_owned();
        if complete {
            body.push_str("#EXT-X-ENDLIST\n");
        }
        let media = parse_media_playlist(
            Url::parse("https://example.com/radio.m3u8").expect("URL"),
            body.as_bytes(),
        )
        .expect("media");
        let variants = Vec::<VariantInfo>::build(&master, &[media]);
        assert_eq!(
            matches!(variants[0].duration, VariantDuration::Unknown),
            !complete
        );
    }
}
