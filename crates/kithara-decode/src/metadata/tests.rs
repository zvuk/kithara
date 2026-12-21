use std::io::{self, Cursor, Read, Seek, SeekFrom};

use kithara_test_utils::kithara;

use super::extract::sanitize;
use crate::{
    TrackMetadata,
    consts::{MAX_EMBEDDED_ARTWORK_BYTES, MAX_METADATA_READ_BYTES},
    test_pools::{pools, pools_with_budget},
};

const PNG: &[u8] = include_bytes!("fixtures/cover.png");
const JPEG: &[u8] = include_bytes!("fixtures/cover.jpg");
const BMP: &[u8] = include_bytes!("fixtures/cover.bmp");
const GIF: &[u8] = include_bytes!("fixtures/cover.gif");
const WEBP: &[u8] = include_bytes!("fixtures/cover.webp");

fn extract<R: Read + Seek + ?Sized>(source: &mut R) -> io::Result<TrackMetadata> {
    super::extract::extract(source, &pools())
}

fn id3_body(frames: &[(&str, &[u8])]) -> Vec<u8> {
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
    body
}

fn synchsafe(size: u32) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| u8::try_from((size >> shift) & 127).expect("synchsafe byte"))
}

fn id3_tag(version: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut bytes = b"ID3".to_vec();
    bytes.extend_from_slice(&[version, 0, flags]);
    bytes.extend(synchsafe(u32::try_from(body.len()).expect("fixture size")));
    bytes.extend_from_slice(body);
    bytes
}

fn id3(frames: &[(&str, &[u8])]) -> Vec<u8> {
    id3_tag(3, 0, &id3_body(frames))
}

/// `ID3v2.3` unsynchronisation inserts `0` after `0xff` at end or before `0`
/// or `0xe0..=0xff`. That prevents MPEG sync words in the body.
fn unsynchronize(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (index, &byte) in bytes.iter().enumerate() {
        out.push(byte);
        if byte == 0xff
            && bytes
                .get(index + 1)
                .is_none_or(|next| *next == 0 || *next >= 0xe0)
        {
            out.push(0);
        }
    }
    out
}

/// An `ID3v2.3` tag that unsynchronises its whole body; frame sizes stay those
/// of the plain frames.
fn id3_unsynchronized(frames: &[(&str, &[u8])]) -> Vec<u8> {
    id3_tag(3, 0x80, &unsynchronize(&id3_body(frames)))
}

/// An `ID3v2.4` tag whose frames unsynchronise one by one, each flag set and
/// each size counting its escaped bytes.
fn id3_v4(frames: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, data, unsync) in frames {
        let data = if *unsync {
            unsynchronize(data)
        } else {
            data.to_vec()
        };
        body.extend_from_slice(name.as_bytes());
        body.extend(synchsafe(u32::try_from(data.len()).expect("fixture size")));
        body.extend_from_slice(&[0, if *unsync { 2 } else { 0 }]);
        body.extend_from_slice(&data);
    }
    id3_tag(4, 0, &body)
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

fn jpeg_picture() -> Vec<u8> {
    let mut picture = b"\x03image/jpeg\0\x03\0".to_vec();
    picture.extend(JPEG);
    picture
}

#[kithara::test]
fn id3_tag_unsynchronization_keeps_picture_bytes_and_following_frames() {
    let bytes = id3_unsynchronized(&[
        ("APIC", &jpeg_picture()),
        ("TIT2", b"\x03Title"),
        ("TPE1", b"\x03Artist"),
    ]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(JPEG));
    assert_eq!(tags.artwork_mime.as_deref(), Some("image/jpeg"));
    assert_eq!(tags.title.as_deref(), Some("Title"));
    assert_eq!(tags.artist.as_deref(), Some("Artist"));
}

#[kithara::test]
fn id3_tag_unsynchronization_reads_an_escaped_frame_size() {
    // A frame of 0xff00 bytes: the `0xff` of its size field precedes `0`, so
    // the tag-level unsynchronisation pads it and the header grows a byte.
    let mut title = vec![3u8];
    title.resize(0xff00, b'A');
    let bytes = id3_unsynchronized(&[("TIT2", &title), ("TPE1", b"\x03Artist")]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref().map(str::len), Some(0xfeff));
    assert_eq!(tags.artist.as_deref(), Some("Artist"));
}

#[kithara::test]
fn id3_tag_unsynchronization_steps_an_escaped_extended_header() {
    // The extended header is 0xff00 bytes long, so its size field ends in
    // `0xff 0x00` and the tag-level unsynchronisation pads the header itself.
    let mut body = b"\0\0\xff\0\0\0\0\0\0\0".to_vec();
    body.resize(4 + 0xff00, 0);
    body.extend(id3_body(&[("TIT2", b"\x03Title")]));
    let bytes = id3_tag(3, 0xc0, &unsynchronize(&body));
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("Title"));
}

#[kithara::test]
fn id3_tag_unsynchronization_skips_oversized_artwork_and_keeps_tags() {
    let mut picture = b"\x03image/jpeg\0\x03\0\xff\x00\xff\xe0".to_vec();
    picture.resize(MAX_EMBEDDED_ARTWORK_BYTES + 64 * 1024 + 1, 0x41);
    let bytes = id3_unsynchronized(&[("APIC", &picture), ("TIT2", b"\x03Title")]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert!(tags.artwork.is_none());
    assert_eq!(tags.title.as_deref(), Some("Title"));
}

#[kithara::test]
fn id3_v4_frame_unsynchronization_stays_per_frame() {
    let bytes = id3_v4(&[
        ("APIC", &jpeg_picture(), true),
        ("TIT2", b"\x03Title", false),
    ]);
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(JPEG));
    assert_eq!(tags.artwork_mime.as_deref(), Some("image/jpeg"));
    assert_eq!(tags.title.as_deref(), Some("Title"));
}

#[kithara::test]
fn id3_tags_are_sanitized_and_typed() {
    let mut picture = b"\x03image/png\0\x03\0".to_vec();
    picture.extend(PNG);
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
        ("APIC", &picture),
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
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(PNG));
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
        u32::try_from(PNG.len())
            .expect("PNG header length")
            .to_be_bytes(),
    );
    picture.extend(PNG);
    let mut bytes = b"fLaC".to_vec();
    for (kind, data) in [(4u8, comments), (0x86, picture)] {
        bytes.push(kind);
        bytes.extend(&u32::try_from(data.len()).expect("fixture").to_be_bytes()[1..]);
        bytes.extend(data);
    }
    let tags = extract(&mut Cursor::new(bytes)).expect("extract");
    assert_eq!(tags.title.as_deref(), Some("Flac title"));
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(PNG));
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

impl Read for Counted {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = Read::read(&mut self.inner, out)?;
        self.read += u64::try_from(count).expect("read size");
        Ok(count)
    }
}

impl Seek for Counted {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        Seek::seek(&mut self.inner, to)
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
    // A legal ancillary chunk fills the image to the exact artwork budget.
    let mut image = PNG[..PNG.len() - 12].to_vec();
    let padding = MAX_EMBEDDED_ARTWORK_BYTES - PNG.len() - 12;
    image.extend(
        u32::try_from(padding)
            .expect("bounded padding")
            .to_be_bytes(),
    );
    image.extend(b"paDd");
    image.resize(image.len() + padding, 0);
    let crc = image[image.len() - padding - 4..]
        .iter()
        .fold(0xffff_ffffu32, |mut crc, byte| {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
            crc
        })
        ^ 0xffff_ffff;
    image.extend(crc.to_be_bytes());
    image.extend(&PNG[PNG.len() - 12..]);
    let mut picture = b"\x03image/png\0\x03\0".to_vec();
    picture.extend(image);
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
#[case::png(PNG, "image/png")]
#[case::jpeg(JPEG, "image/jpeg")]
#[case::bmp(BMP, "image/bmp")]
#[case::gif(GIF, "image/gif")]
#[case::webp(WEBP, "image/webp")]
fn artwork_requires_complete_image_framing(#[case] bytes: &[u8], #[case] mime: &str) {
    let mut tags = TrackMetadata::default();
    tags.picture(bytes, "image/unknown");
    assert_eq!(tags.artwork.as_deref().map(Vec::as_slice), Some(bytes));
    assert_eq!(tags.artwork_mime.as_deref(), Some(mime));
    for end in 0..bytes.len() {
        let mut picture = b"\x03image/unknown\0\x03\0".to_vec();
        picture.extend(&bytes[..end]);
        let tags = extract(&mut Cursor::new(id3(&[
            ("APIC", &picture),
            ("TIT2", b"\x03Retained"),
        ])))
        .expect("extract");
        assert!(tags.artwork.is_none(), "{mime} prefix {end}");
        assert!(tags.artwork_mime.is_none());
        assert_eq!(tags.title.as_deref(), Some("Retained"));
    }
}

#[kithara::test]
fn malformed_artwork_lengths_keep_text_tags() {
    let mut malformed_png = PNG.to_vec();
    malformed_png[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    let mut malformed_jpeg = JPEG.to_vec();
    malformed_jpeg[4..6].copy_from_slice(&u16::MAX.to_be_bytes());
    let mut malformed_bmp = BMP.to_vec();
    malformed_bmp[2..6].copy_from_slice(&54u32.to_le_bytes());
    for image in [malformed_png, malformed_jpeg, malformed_bmp] {
        let mut picture = b"\x03image/unknown\0\x03\0".to_vec();
        picture.extend(image);
        let tags = extract(&mut Cursor::new(id3(&[
            ("APIC", &picture),
            ("TIT2", b"\x03Retained"),
        ])))
        .expect("extract");
        assert!(tags.artwork.is_none());
        assert_eq!(tags.title.as_deref(), Some("Retained"));
    }
}

fn riff_webp(chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
    let mut body = b"WEBP".to_vec();
    for (kind, payload) in chunks {
        body.extend_from_slice(*kind);
        body.extend_from_slice(
            &u32::try_from(payload.len())
                .expect("fixture size")
                .to_le_bytes(),
        );
        body.extend_from_slice(payload);
        if payload.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(
        &u32::try_from(body.len())
            .expect("fixture size")
            .to_le_bytes(),
    );
    out.extend(body);
    out
}

#[kithara::test]
fn bmp_validation_checks_required_pixel_payload_length() {
    let mut single_pixel_byte = BMP[..55].to_vec();
    single_pixel_byte[2..6].copy_from_slice(&55u32.to_le_bytes());

    let mut one_byte_short = BMP[..BMP.len() - 1].to_vec();
    let short_len = u32::try_from(one_byte_short.len()).expect("fixture size");
    one_byte_short[2..6].copy_from_slice(&short_len.to_le_bytes());

    for truncated in [single_pixel_byte, one_byte_short] {
        let mut tags = TrackMetadata::default();
        tags.picture(&truncated, "image/bmp");
        assert!(tags.artwork.is_none());
        assert!(tags.artwork_mime.is_none());
    }

    let mut top_down = BMP.to_vec();
    top_down[22..26].copy_from_slice(&(-16i32).to_le_bytes());
    let mut tags = TrackMetadata::default();
    tags.picture(&top_down, "image/bmp");
    assert_eq!(
        tags.artwork.as_deref().map(Vec::as_slice),
        Some(top_down.as_slice())
    );
    assert_eq!(tags.artwork_mime.as_deref(), Some("image/bmp"));
}

fn bmp_rle(compression: u32, bpp: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0u8; 54 + payload.len()];
    bytes[0..2].copy_from_slice(b"BM");
    let size = u32::try_from(bytes.len()).expect("fixture size");
    bytes[2..6].copy_from_slice(&size.to_le_bytes());
    bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
    bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
    bytes[18..22].copy_from_slice(&2i32.to_le_bytes());
    bytes[22..26].copy_from_slice(&2i32.to_le_bytes());
    bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
    bytes[28..30].copy_from_slice(&bpp.to_le_bytes());
    bytes[30..34].copy_from_slice(&compression.to_le_bytes());
    bytes[54..].copy_from_slice(payload);
    bytes
}

#[kithara::test]
fn bmp_rle_validation_walks_records_and_requires_end_of_bitmap() {
    for valid in [
        bmp_rle(1, 8, &[0x00, 0x01]),
        bmp_rle(2, 4, &[0x00, 0x01]),
        bmp_rle(
            1,
            8,
            &[
                0x02, 0x05, 0x00, 0x00, 0x00, 0x02, 0x01, 0x01, 0x00, 0x03, 0xaa, 0xbb, 0xcc, 0x00,
                0x00, 0x01,
            ],
        ),
        bmp_rle(
            2,
            4,
            &[
                0x02, 0x12, 0x00, 0x03, 0x12, 0x30, 0x00, 0x05, 0x12, 0x34, 0x50, 0x00, 0x00, 0x01,
            ],
        ),
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(&valid, "image/bmp");
        assert_eq!(
            tags.artwork.as_deref().map(Vec::as_slice),
            Some(valid.as_slice())
        );
        assert_eq!(tags.artwork_mime.as_deref(), Some("image/bmp"));
    }

    for invalid in [
        bmp_rle(1, 8, &[0x00]),
        bmp_rle(1, 8, &[0x02, 0x05]),
        bmp_rle(2, 4, &[0x02, 0x12]),
        bmp_rle(1, 8, &[0x00, 0x00]),
        bmp_rle(1, 8, &[0x00, 0x02, 0x01]),
        bmp_rle(1, 8, &[0x00, 0x02, 0x00, 0x01]),
        bmp_rle(1, 8, &[0x00, 0x03, 0xaa, 0xbb, 0xcc]),
        bmp_rle(1, 8, &[0x00, 0x03, 0xaa, 0x00, 0x01, 0x00]),
        bmp_rle(2, 4, &[0x00, 0x05, 0x12, 0x34, 0x50]),
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(&invalid, "image/bmp");
        assert!(tags.artwork.is_none());
        assert!(tags.artwork_mime.is_none());
    }
}

#[kithara::test]
fn webp_validation_checks_frame_headers_and_extended_chunks() {
    let valid_vp8_chunk = &WEBP[20..];
    let valid_vp8l_chunk = [0x2f, 0x00, 0x00, 0x00, 0x00, 0x10, 0x07, 0x10];
    let valid_vp8x_chunk = [0x00, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x0f, 0x00, 0x00];
    let valid_vp8x_anim_chunk = [0x02, 0x00, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x0f, 0x00, 0x00];
    let valid_anim_chunk = [0x00; 6];

    let mut anmf_valid = vec![0u8; 16];
    anmf_valid.extend_from_slice(b"VP8L");
    anmf_valid.extend_from_slice(
        &u32::try_from(valid_vp8l_chunk.len())
            .expect("fixture size")
            .to_le_bytes(),
    );
    anmf_valid.extend_from_slice(&valid_vp8l_chunk);

    for valid in [
        riff_webp(&[(b"VP8L", &valid_vp8l_chunk)]),
        riff_webp(&[(b"VP8X", &valid_vp8x_chunk), (b"VP8 ", valid_vp8_chunk)]),
        riff_webp(&[
            (b"VP8X", &valid_vp8x_anim_chunk),
            (b"ANIM", &valid_anim_chunk),
            (b"ANMF", &anmf_valid),
        ]),
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(&valid, "image/webp");
        assert_eq!(
            tags.artwork.as_deref().map(Vec::as_slice),
            Some(valid.as_slice())
        );
        assert_eq!(tags.artwork_mime.as_deref(), Some("image/webp"));
    }

    let vp8_zero_dims = [
        0x20, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x00, 0x00, 0x10, 0x00, 0x00,
    ];
    let vp8_truncated_partition = [0xe0, 0x0f, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00];
    let vp8_interframe = [
        0x21, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x00,
    ];
    let vp8l_header_only = [0x2f, 0x00, 0x00, 0x00, 0x00];
    let vp8l_bad_version = [0x2f, 0x00, 0x00, 0x00, 0x20, 0x10];
    let anmf_without_frame = vec![0u8; 16];

    for invalid in [
        riff_webp(&[(b"VP8 ", &vp8_zero_dims)]),
        riff_webp(&[(b"VP8 ", &vp8_truncated_partition)]),
        riff_webp(&[(b"VP8 ", &vp8_interframe)]),
        riff_webp(&[(b"VP8L", &vp8l_header_only)]),
        riff_webp(&[(b"VP8L", &vp8l_bad_version)]),
        riff_webp(&[(b"VP8X", &valid_vp8x_chunk)]),
        riff_webp(&[(b"VP8X", &valid_vp8x_chunk), (b"ANMF", &anmf_valid)]),
        riff_webp(&[(b"VP8X", &valid_vp8x_anim_chunk), (b"ANMF", &anmf_valid)]),
        riff_webp(&[
            (b"VP8X", &valid_vp8x_chunk),
            (b"ANIM", &valid_anim_chunk),
            (b"ANMF", &anmf_valid),
        ]),
        riff_webp(&[
            (b"VP8X", &valid_vp8x_anim_chunk),
            (b"ANIM", &[0u8; 5]),
            (b"ANMF", &anmf_valid),
        ]),
        riff_webp(&[
            (b"VP8X", &valid_vp8x_anim_chunk),
            (b"ANIM", &valid_anim_chunk),
            (b"ANMF", &anmf_without_frame),
        ]),
    ] {
        let mut tags = TrackMetadata::default();
        tags.picture(&invalid, "image/webp");
        assert!(tags.artwork.is_none());
        assert!(tags.artwork_mime.is_none());
    }
}

#[kithara::test]
fn mp4_text_respects_the_data_type_indicator() {
    for (kind, payload, expected) in [
        (
            2u8,
            "\u{41c}\u{443}\u{437}\u{44b}\u{43a}\u{430} \u{1f3b5}"
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>(),
            Some("\u{41c}\u{443}\u{437}\u{44b}\u{43a}\u{430} \u{1f3b5}"),
        ),
        (1, "Caf\u{e9}".as_bytes().to_vec(), Some("Caf\u{e9}")),
        (2, vec![0, 65, 0], None),
        (21, vec![0, 65], None),
    ] {
        let mut data = vec![0, 0, 0, kind, 0, 0, 0, 0];
        data.extend(payload);
        let mut meta = vec![0; 4];
        meta.extend(atom(*b"ilst", &atom(*b"\xa9nam", &atom(*b"data", &data))));
        let mut bytes = atom(*b"ftyp", b"M4A \0\0\0\0");
        bytes.extend(atom(*b"moov", &atom(*b"meta", &meta)));
        let tags = extract(&mut Cursor::new(bytes)).expect("extract");
        assert_eq!(tags.title.as_deref(), expected);
    }
}

#[kithara::test]
fn artwork_merge_preserves_the_bytes_and_mime_pair() {
    let embedded = TrackMetadata {
        artwork: Some(kithara_platform::sync::Arc::new(PNG.to_vec())),
        artwork_mime: Some("image/png".into()),
        ..TrackMetadata::default()
    };
    for mime in [None, Some("image/jpeg".to_owned())] {
        let mut explicit = TrackMetadata {
            artwork: Some(kithara_platform::sync::Arc::new(JPEG.to_vec())),
            artwork_mime: mime.clone(),
            ..TrackMetadata::default()
        };
        explicit.fill_missing_from(&embedded);
        assert_eq!(explicit.artwork.as_deref().map(Vec::as_slice), Some(JPEG));
        assert_eq!(explicit.artwork_mime, mime);
    }
    let mut absent = TrackMetadata {
        artwork_mime: Some("image/jpeg".into()),
        ..TrackMetadata::default()
    };
    absent.fill_missing_from(&embedded);
    assert_eq!(absent.artwork, embedded.artwork);
    assert_eq!(absent.artwork_mime, embedded.artwork_mime);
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
