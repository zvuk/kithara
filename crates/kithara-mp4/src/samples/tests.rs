use kithara_test_utils::kithara;

use super::read_samples;
use crate::{
    consts,
    fixture::{CountingSource, mdat_bytes, media_segment},
};

/// A media segment carries no `moov`, so this is the walk a whole-file
/// parser cannot do: `moof` then `mdat`, addressed by `trun`.
#[kithara::test]
fn samples_of_a_media_segment_tile_the_mdat_payload() {
    let source = CountingSource::new(media_segment(0));
    let total = source.total();

    let samples = read_samples(&source, total, consts::TRACK_ID).expect("media segment samples");

    assert_eq!(
        u32::try_from(samples.len()).expect("sample count fits u32"),
        consts::SAMPLES_PER_FRAGMENT
    );

    // The first sample starts where the `mdat` payload does: everything
    // before it is the `moof` plus the `mdat` header.
    let payload_start = total - u64::try_from(mdat_bytes()).expect("test mdat fits u64");
    let mut expected_start = payload_start;
    for (idx, sample) in samples.iter().enumerate() {
        let index = u64::try_from(idx).expect("sample index fits u64");
        assert_eq!(sample.byte_range.start, expected_start);
        assert_eq!(
            sample.byte_range.end - sample.byte_range.start,
            u64::from(consts::SAMPLE_BYTES)
        );
        assert_eq!(sample.decode_ticks, index * u64::from(consts::SAMPLE_TICKS));
        assert_eq!(sample.duration_ticks, consts::SAMPLE_TICKS);
        expected_start = sample.byte_range.end;
    }
    assert_eq!(
        expected_start, total,
        "samples must tile the whole mdat payload"
    );
}

/// A media segment past the first carries its own `tfdt`, so its samples
/// come out on the track timeline rather than restarting at zero.
#[kithara::test]
fn a_later_segment_keeps_its_absolute_decode_time() {
    const INDEX: u32 = 3;

    let source = CountingSource::new(media_segment(INDEX));
    let total = source.total();

    let samples = read_samples(&source, total, consts::TRACK_ID).expect("media segment samples");
    let first = samples.first().expect("segment has samples");

    assert_eq!(
        first.decode_ticks,
        u64::from(INDEX)
            * u64::from(consts::SAMPLES_PER_FRAGMENT)
            * u64::from(consts::SAMPLE_TICKS)
    );
}

/// The sample walk reads headers too: it never pulls the payload it is
/// describing.
#[kithara::test]
fn the_sample_walk_does_not_read_the_payload() {
    let source = CountingSource::new(media_segment(0));
    let total = source.total();

    read_samples(&source, total, consts::TRACK_ID).expect("media segment samples");

    let delivered = source.delivered();
    assert!(
        delivered < consts::WALK_BUDGET_BYTES,
        "sample walk pulled {delivered} bytes from a {total}-byte segment; \
         the mdat payload must be seeked over, not read"
    );
}

/// An unknown track falls back to the segment's only `traf`, which is how a
/// single-track segment addresses itself.
#[kithara::test]
fn an_unknown_track_falls_back_to_the_only_traf() {
    let source = CountingSource::new(media_segment(0));
    let total = source.total();

    let samples =
        read_samples(&source, total, consts::TRACK_ID + 99).expect("media segment samples");

    assert_eq!(
        u32::try_from(samples.len()).expect("sample count fits u32"),
        consts::SAMPLES_PER_FRAGMENT
    );
}

fn largesize_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = u64::try_from(payload.len() + 16).expect("test box fits u64");
    let mut bytes = Vec::with_capacity(payload.len() + 16);
    bytes.extend_from_slice(&1u32.to_be_bytes());
    bytes.extend_from_slice(&kind);
    bytes.extend_from_slice(&total.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

#[kithara::test]
fn largesize_prefix_moof_and_mdat_preserve_sample_table() {
    let base = media_segment(0);
    let moof_len = usize::try_from(u32::from_be_bytes(
        base[0..4].try_into().expect("moof size"),
    ))
    .expect("usize");
    assert_eq!(&base[4..8], b"moof");
    assert_eq!(&base[moof_len + 4..moof_len + 8], b"mdat");

    let mut moof_payload = base[8..moof_len].to_vec();
    let tail_start = moof_payload.len() - 4;
    let data_offset = i32::from_be_bytes(
        moof_payload[tail_start..]
            .try_into()
            .expect("trun data_offset"),
    );
    assert_eq!(
        data_offset,
        i32::try_from(moof_len + 8).expect("data offset fits i32")
    );
    moof_payload[tail_start..].copy_from_slice(&(data_offset + 16).to_be_bytes());

    let mut bytes = largesize_box(*b"free", b"pad!");
    bytes.extend_from_slice(&largesize_box(*b"moof", &moof_payload));
    bytes.extend_from_slice(&largesize_box(*b"mdat", &base[moof_len + 8..]));

    let source = CountingSource::new(bytes);
    let total = source.total();
    let samples = read_samples(&source, total, consts::TRACK_ID).expect("largesize samples");

    assert_eq!(
        u32::try_from(samples.len()).expect("sample count fits u32"),
        consts::SAMPLES_PER_FRAGMENT
    );
    let payload_start = total - u64::try_from(mdat_bytes()).expect("mdat fits u64");
    assert_eq!(samples[0].byte_range.start, payload_start);
    assert_eq!(samples.last().expect("last sample").byte_range.end, total);
}

#[kithara::test]
fn size_to_end_mdat_tiles_the_remaining_segment() {
    let mut bytes = media_segment(0);
    let moof_len = usize::try_from(u32::from_be_bytes(
        bytes[0..4].try_into().expect("moof size"),
    ))
    .expect("usize");
    assert_eq!(&bytes[moof_len + 4..moof_len + 8], b"mdat");
    bytes[moof_len..moof_len + 4].copy_from_slice(&0u32.to_be_bytes());

    let source = CountingSource::new(bytes);
    let total = source.total();
    let samples = read_samples(&source, total, consts::TRACK_ID).expect("size-to-end samples");

    assert_eq!(
        u32::try_from(samples.len()).expect("sample count fits u32"),
        consts::SAMPLES_PER_FRAGMENT
    );
    let payload_start = total - u64::try_from(mdat_bytes()).expect("mdat fits u64");
    assert_eq!(samples[0].byte_range.start, payload_start);
    assert_eq!(samples.last().expect("last sample").byte_range.end, total);
}

#[kithara::test]
fn malformed_segment_box_headers_are_rejected() {
    let truncated_eight = CountingSource::new(vec![0, 0, 0, 8, b'm', b'o']);
    assert!(read_samples(&truncated_eight, truncated_eight.total(), consts::TRACK_ID).is_err());

    let mut truncated_ext = vec![0, 0, 0, 1];
    truncated_ext.extend_from_slice(b"free");
    truncated_ext.extend_from_slice(&[0; 4]);
    let truncated_ext = CountingSource::new(truncated_ext);
    assert!(read_samples(&truncated_ext, truncated_ext.total(), consts::TRACK_ID).is_err());

    let too_small = CountingSource::new(vec![0, 0, 0, 4, b'j', b'u', b'n', b'k']);
    assert!(read_samples(&too_small, too_small.total(), consts::TRACK_ID).is_err());

    let mut small_ext = Vec::new();
    small_ext.extend_from_slice(&1u32.to_be_bytes());
    small_ext.extend_from_slice(b"free");
    small_ext.extend_from_slice(&15u64.to_be_bytes());
    let small_ext = CountingSource::new(small_ext);
    assert!(read_samples(&small_ext, small_ext.total(), consts::TRACK_ID).is_err());

    let mut overflow = vec![0, 0, 0, 8, b'f', b'r', b'e', b'e'];
    overflow.extend_from_slice(&1u32.to_be_bytes());
    overflow.extend_from_slice(b"free");
    overflow.extend_from_slice(&u64::MAX.to_be_bytes());
    let overflow = CountingSource::new(overflow);
    assert!(read_samples(&overflow, overflow.total(), consts::TRACK_ID).is_err());

    let mut past_end = Vec::new();
    past_end.extend_from_slice(&64u32.to_be_bytes());
    past_end.extend_from_slice(b"free");
    let past_end = CountingSource::new(past_end);
    assert!(read_samples(&past_end, past_end.total(), consts::TRACK_ID).is_err());
}
