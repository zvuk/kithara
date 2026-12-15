use std::io::{self, Cursor, Read, Seek};

use kithara_test_utils::kithara;

use super::extract::sanitize;
use crate::{
    TrackMetadata,
    consts::{MAX_EMBEDDED_ARTWORK_BYTES, MAX_METADATA_READ_BYTES},
    test_pools::{pools, pools_with_budget},
};

const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n";

fn extract<R: Read + Seek + ?Sized>(source: &mut R) -> io::Result<TrackMetadata> {
    super::extract::extract(source, &pools())
}

fn id3(frames: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, data) in frames {
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(
            &u32::try_from(data.len())
                .expect("fixture size")
                .to_be_bytes(),
        );
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(data);
    }
    let size = u32::try_from(body.len()).expect("fixture size");
    let mut bytes = b"ID3\x03\0\0".to_vec();
    for shift in [21, 14, 7, 0] {
        bytes.push(u8::try_from((size >> shift) & 127).expect("synchsafe byte"));
    }
    bytes.extend(body);
    bytes
}

fn atom(kind: [u8; 4], bytes: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(bytes.len() + 8)
        .expect("fixture size")
        .to_be_bytes()
        .to_vec();
    out.extend(kind);
    out.extend(bytes);
    out
}

#[kithara::test]
fn metadata_scratch_respects_the_injected_pool_budget_and_restores_source() {
    let region = pools_with_budget(64);
    let mut title = [b'a'; 512];
    title[0] = 3;
    let bytes = id3(&[("TIT2", &title)]);
    let mut source = Cursor::new(bytes);
    let tags = super::extract::extract(&mut source, &region).expect("source restore");
    assert!(tags.title.is_none());
    assert_eq!(source.position(), 0);
    assert!(region.stats().allocated_bytes <= 64);
}

#[kithara::test]
fn utf16_tags_preserve_bom_order_and_replace_unpaired_surrogates() {
    let bytes = id3(&[
        ("TIT2", b"\x01\xff\xfeT\0i\0t\0l\0e\0"),
        ("TPE1", b"\x02\0A\xd8\0\0B"),
    ]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("Title"));
    assert_eq!(tags.artist.as_deref(), Some("A\u{fffd}B"));
}

#[kithara::test]
fn id3_unsynchronization_compacts_pooled_picture_bytes() {
    let mut bytes = id3(&[("APIC", b"\x03image/jpeg\0\x03\0\xff\xd8\xff\0\xe0")]);
    bytes[5] = 0x80;
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(
        tags.artwork.as_deref().map(Vec::as_slice),
        Some(b"\xff\xd8\xff\xe0".as_slice())
    );
    assert_eq!(tags.artwork_mime.as_deref(), Some("image/jpeg"));
}

#[kithara::test]
fn id3_tags_are_sanitized_and_typed() {
    let bytes = id3(&[
        ("TIT2", b"\x03 \x1b[31mTitle\x1b[0m\x07\0 "),
        ("TPE1", b"\x03Artist"),
        ("TALB", b"\x03Album"),
        ("TPE2", b"\x03Various"),
        ("TRCK", b"\x033/12"),
        ("TBPM", b"\x03128.5"),
        ("TKEY", b"\x03Am"),
        ("TXXX", b"\x03replaygain_track_gain\0-7.5 dB"),
        ("TXXX", b"\x03REPLAYGAIN_ALBUM_GAIN\0+2.0 dB"),
        ("APIC", b"\x03image/png\0\x03\0\x89PNG\r\n\x1a\n"),
    ]);
    let mut source = Cursor::new(bytes);
    let tags = extract(&mut source).expect("restored source");
    assert_eq!(source.position(), 0);
    assert_eq!(tags.title.as_deref(), Some("Title"));
    assert_eq!(tags.artist.as_deref(), Some("Artist"));
    assert_eq!(tags.album.as_deref(), Some("Album"));
    assert_eq!(tags.album_artist.as_deref(), Some("Various"));
    assert_eq!(tags.track_number, Some(3));
    assert_eq!(tags.bpm, Some(128.5));
    assert_eq!(tags.initial_key.as_deref(), Some("Am"));
    assert_eq!(tags.replaygain_track_gain_db, Some(-7.5));
    assert_eq!(tags.replaygain_album_gain_db, Some(2.0));
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(PNG_HEADER));
    assert_eq!(tags.artwork_mime.as_deref(), Some("image/png"));
}

#[kithara::test]
fn flac_comments_and_picture_are_extracted() {
    let comment = b"TITLE=Flac title";
    let mut comments = vec![0; 4];
    comments.extend(1u32.to_le_bytes());
    comments.extend(u32::try_from(comment.len()).expect("fixture").to_le_bytes());
    comments.extend(comment);
    let mut picture = 3u32.to_be_bytes().to_vec();
    picture.extend(9u32.to_be_bytes());
    picture.extend(b"image/png");
    picture.extend([0; 20]);
    picture.extend(
        u32::try_from(PNG_HEADER.len())
            .expect("PNG header length")
            .to_be_bytes(),
    );
    picture.extend(PNG_HEADER);
    let mut bytes = b"fLaC".to_vec();
    for (kind, data) in [(4u8, comments), (0x86, picture)] {
        bytes.push(kind);
        bytes.extend(&u32::try_from(data.len()).expect("fixture").to_be_bytes()[1..]);
        bytes.extend(data);
    }
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("Flac title"));
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(PNG_HEADER));
}

#[kithara::test]
fn m4a_ilst_tags_are_extracted() {
    let mut fields = Vec::new();
    for (key, value) in [
        (b"\xa9nam", b"M4A title".as_slice()),
        (b"aART", b"Album artist"),
    ] {
        let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
        data.extend(value);
        fields.extend(atom(*key, &atom(*b"data", &data)));
    }
    let mut meta = vec![0; 4];
    meta.extend(atom(*b"ilst", &fields));
    let mut bytes = atom(*b"ftyp", b"M4A \0\0\0\0");
    bytes.extend(atom(*b"moov", &atom(*b"udta", &atom(*b"meta", &meta))));
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("M4A title"));
    assert_eq!(tags.album_artist.as_deref(), Some("Album artist"));
}

#[kithara::test]
fn oversized_picture_is_skipped_before_reading_payload() {
    let image = vec![0u8; 32 * 1024 * 1024];
    let bytes = id3(&[("TIT2", b"\x03Still playable"), ("APIC", &image)]);
    let mut source = Counted {
        inner: Cursor::new(bytes),
        read: 0,
    };
    let tags = extract(&mut source).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("Still playable"));
    assert!(tags.artwork.is_none());
    assert!(source.read < 1024);
    assert!(source.read <= MAX_METADATA_READ_BYTES);
    assert!(MAX_EMBEDDED_ARTWORK_BYTES <= 2 * 1024 * 1024);
}

struct Counted {
    inner: Cursor<Vec<u8>>,
    read: u64,
}
impl std::io::Read for Counted {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = std::io::Read::read(&mut self.inner, out)?;
        self.read += u64::try_from(count).expect("read size");
        Ok(count)
    }
}
impl std::io::Seek for Counted {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        std::io::Seek::seek(&mut self.inner, to)
    }
}

#[kithara::test]
fn escape_sequences_and_empty_tags_are_removed() {
    assert_eq!(
        sanitize(" \x1b]0;window\x07 Hello\x1b]url\x1b\\ world\0 "),
        Some("Hello world".into())
    );
    assert_eq!(sanitize(" \0\x07\x1b[32m "), None);
}

#[kithara::test]
fn malformed_prefix_corpus_never_panics_and_restores_cursor() {
    let valid = id3(&[("APIC", b"\x03image/png\0"), ("TBPM", b"\x03NaN")]);
    for end in 0..=valid.len() {
        let mut source = Cursor::new(valid[..end].to_vec());
        let tags = extract(&mut source).expect("cursor restore");
        assert_eq!(source.position(), 0);
        assert!(tags.artwork.is_none());
        assert!(tags.bpm.is_none());
    }
    for prefix in [
        b"fLaC\xff\xff\xff\xff".as_slice(),
        b"\0\0\0\x01moov\xff\xff\xff\xff\xff\xff\xff\xff",
        b"OggS\0\xff",
    ] {
        let mut source = Cursor::new(prefix.to_vec());
        let _ = extract(&mut source).expect("cursor restore");
        assert_eq!(source.position(), 0);
    }
}

#[kithara::test]
fn exact_artwork_limit_is_retained_and_larger_payload_is_rejected() {
    let mut picture = b"\x03image/png\0\x03\0".to_vec();
    let size = picture.len() + MAX_EMBEDDED_ARTWORK_BYTES;
    picture.extend(PNG_HEADER);
    picture.resize(size, 1);
    let tags = extract(&mut Cursor::new(id3(&[("APIC", &picture)]))).expect("extract");
    assert_eq!(
        tags.artwork.as_ref().map(|bytes| bytes.len()),
        Some(MAX_EMBEDDED_ARTWORK_BYTES)
    );
    picture.push(1);
    let tags = extract(&mut Cursor::new(id3(&[("APIC", &picture)]))).expect("extract");
    assert!(tags.artwork.is_none());
}

#[kithara::test]
fn total_read_budget_includes_multiple_tag_frames() {
    let mut text = vec![b'a'; 1024 * 1024];
    text[0] = 3;
    let bytes = id3(&[
        ("TIT2", &text),
        ("TPE1", &text),
        ("TALB", &text),
        ("TKEY", &text),
        ("TBPM", b"\x03120"),
    ]);
    let mut source = Counted {
        inner: Cursor::new(bytes),
        read: 0,
    };
    let tags = extract(&mut source).expect("source restore");
    assert!(source.read <= MAX_METADATA_READ_BYTES);
    assert_eq!(source.inner.position(), 0);
    assert!(tags.bpm.is_none());
}

#[kithara::test]
fn malformed_artwork_is_omitted_without_losing_text_tags() {
    let bytes = id3(&[
        ("APIC", b"\x03image/png\0\x03\0PNG"),
        ("TIT2", b"\x03Still tagged"),
    ]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert!(tags.artwork.is_none());
    assert!(tags.artwork_mime.is_none());
    assert_eq!(tags.title.as_deref(), Some("Still tagged"));
}

#[kithara::test]
fn artwork_requires_a_recognized_image_signature() {
    for (bytes, mime) in [
        (PNG_HEADER, "image/png"),
        (b"\xff\xd8\xff".as_slice(), "image/jpeg"),
        (b"RIFF\0\0\0\0WEBP".as_slice(), "image/webp"),
        (b"GIF87a".as_slice(), "image/gif"),
        (b"GIF89a".as_slice(), "image/gif"),
        (b"BM".as_slice(), "image/bmp"),
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(bytes, "image/unknown");
        assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(bytes));
        assert_eq!(tags.artwork_mime.as_deref(), Some(mime));
    }
    for bytes in [
        b"PNG".as_slice(),
        b"\x89PNG\r\n\x1a",
        b"\xff\xd8",
        b"RIFF\0\0\0\0WEB",
        b"GIF89",
        b"B",
        b"",
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(bytes, "image/png");
        assert!(tags.artwork.is_none());
        assert!(tags.artwork_mime.is_none());
    }
}

#[cfg(all(not(target_arch = "wasm32"), any(feature = "symphonia", apple_backend)))]
mod backend {
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
    use kithara_test_fixtures::assets::signal_profile_mp3_libmp3lame_44100_1ch;

    use super::*;
    use crate::{
        DecoderBackend, DecoderConfig, DecoderFactory,
        test_pools::{TestPools, pools},
    };

    #[kithara::test(native)]
    fn mpeg_factory_exposes_tags_through_decoder_wrappers() {
        let mut audio = signal_profile_mp3_libmp3lame_44100_1ch().bytes();
        while audio.starts_with(b"ID3") {
            let length =
                usize::try_from(kithara_stream::id3v2_tag_len(audio).expect("fixture ID3 header"))
                    .expect("fixture size");
            audio = &audio[length..];
        }
        let mut bytes = id3(&[("TIT2", b"\x03Container title"), ("TBPM", b"\x03125")]);
        bytes.extend(audio);
        let media = MediaInfo::builder()
            .codec(AudioCodec::Mp3)
            .container(ContainerFormat::MpegAudio)
            .build();
        let backends: &[DecoderBackend] = &[
            #[cfg(feature = "symphonia")]
            DecoderBackend::Symphonia,
            #[cfg(apple_backend)]
            DecoderBackend::Apple,
        ];
        for backend in backends {
            let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
                .backend(*backend)
                .pools(pools())
                .build();
            let decoder =
                DecoderFactory::create_from_media_info(Cursor::new(bytes.clone()), &media, config)
                    .expect("tagged MPEG decoder");
            assert_eq!(decoder.metadata().title.as_deref(), Some("Container title"));
            assert_eq!(decoder.metadata().bpm, Some(125.0));
        }
    }
}
