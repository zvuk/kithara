use super::{StreamBackend, StreamEncoder};
use crate::{EncodeError, EncodedAccessUnit};

mod consts {
    use super::{StreamBackend, StreamEncoder};

    pub(super) const STREAM_BIT_RATE: u64 = 128_000;
    pub(super) const STREAM_CHANNELS: u16 = 2;
    pub(super) const FRAMES: usize = 4_096;
    pub(super) const STREAM_SAMPLE_RATE: u32 = 48_000;

    #[cfg(feature = "ffmpeg")]
    pub(super) const FFMPEG_BACKEND: StreamBackend = StreamBackend::Ffmpeg;
    #[cfg(feature = "ffmpeg")]
    pub(super) const FFMPEG_PRIMING_FRAMES: usize = StreamEncoder::FRAME_SAMPLES;

    #[cfg(feature = "fdk-aac")]
    pub(super) const FDK_BACKEND: StreamBackend = StreamBackend::Fdk;
    #[cfg(feature = "fdk-aac")]
    pub(super) const FDK_PRIMING_FRAMES: usize = 2 * StreamEncoder::FRAME_SAMPLES;
}

fn encode_in_chunks(
    backend: StreamBackend,
    samples: &[f32],
    chunk_frames: usize,
    timescale: u32,
) -> Vec<EncodedAccessUnit> {
    let mut encoder = StreamEncoder::builder()
        .backend(backend)
        .sample_rate(consts::STREAM_SAMPLE_RATE)
        .channels(consts::STREAM_CHANNELS)
        .bit_rate(consts::STREAM_BIT_RATE)
        .timescale(timescale)
        .build()
        .expect("stream encoder");
    let mut units = Vec::new();
    for chunk in samples.chunks(chunk_frames * usize::from(consts::STREAM_CHANNELS)) {
        units.extend(encoder.push(chunk).expect("push"));
    }
    units.extend(encoder.finish().expect("finish"));
    units
}

fn chunking_does_not_change_the_encoded_stream(samples: &[f32], backend: StreamBackend) {
    let whole = encode_in_chunks(backend, samples, consts::FRAMES, consts::STREAM_SAMPLE_RATE);
    let framed = encode_in_chunks(
        backend,
        samples,
        StreamEncoder::FRAME_SAMPLES,
        consts::STREAM_SAMPLE_RATE,
    );
    let ragged = encode_in_chunks(backend, samples, 333, consts::STREAM_SAMPLE_RATE);

    assert!(!whole.is_empty(), "encoder produced no access units");
    assert_eq!(whole, framed);
    assert_eq!(whole, ragged);
}

fn timestamps_start_at_zero_and_advance_by_one_frame(
    samples: &[f32],
    backend: StreamBackend,
    priming_frames: usize,
) {
    let frame_samples = u64::try_from(StreamEncoder::FRAME_SAMPLES).expect("frame size fits u64");
    let encoded_frames =
        u64::try_from(consts::FRAMES + priming_frames).expect("frame count fits u64");

    for timescale in [consts::STREAM_SAMPLE_RATE, 90_000] {
        let rescale =
            |frames: u64| frames * u64::from(timescale) / u64::from(consts::STREAM_SAMPLE_RATE);
        let units = encode_in_chunks(backend, samples, StreamEncoder::FRAME_SAMPLES, timescale);

        let mut expected_pts = 0;
        for unit in &units {
            assert!(!unit.bytes.is_empty(), "access unit payload is empty");
            assert!(unit.is_sync, "every AAC-LC access unit is a sync point");
            assert_eq!(unit.pts, expected_pts, "timescale {timescale}");
            assert_eq!(unit.dts, unit.pts, "AAC access units are not reordered");
            assert_eq!(
                u64::from(unit.duration),
                rescale(frame_samples),
                "timescale {timescale}"
            );
            expected_pts += u64::from(unit.duration);
        }

        assert_eq!(
            expected_pts,
            rescale(encoded_frames),
            "the stream covers the pushed audio plus {priming_frames} frames of priming"
        );
    }
}

fn a_fractional_timescale_ratio_keeps_durations_on_the_pts_timeline(
    samples: &[f32],
    backend: StreamBackend,
    priming_frames: usize,
) {
    const SOURCE_RATE: u32 = 44_100;
    const TIMESCALE: u32 = 90_000;

    let mut encoder = StreamEncoder::builder()
        .backend(backend)
        .sample_rate(SOURCE_RATE)
        .channels(consts::STREAM_CHANNELS)
        .bit_rate(consts::STREAM_BIT_RATE)
        .timescale(TIMESCALE)
        .build()
        .expect("stream encoder");
    let mut units = encoder.push(samples).expect("push");
    units.extend(encoder.finish().expect("finish"));

    let mut expected_pts = 0;
    for unit in &units {
        assert_eq!(
            unit.pts, expected_pts,
            "durations must tile the pts timeline"
        );
        expected_pts += u64::from(unit.duration);
    }

    let frames = u64::try_from(consts::FRAMES + priming_frames).expect("fits u64");
    let ticks = frames * u64::from(TIMESCALE);
    assert_eq!(
        expected_pts,
        (ticks + u64::from(SOURCE_RATE) / 2) / u64::from(SOURCE_RATE),
        "the stream ends on the rounded rescale of the encoded frames"
    );
}

fn new_rejects_a_channel_count_the_encoder_cannot_carry(backend: StreamBackend) {
    assert!(
        StreamEncoder::builder()
            .backend(backend)
            .sample_rate(consts::STREAM_SAMPLE_RATE)
            .channels(9)
            .bit_rate(consts::STREAM_BIT_RATE)
            .timescale(consts::STREAM_SAMPLE_RATE)
            .build()
            .is_err(),
        "AAC-LC carries no 9-channel layout"
    );
}

fn push_rejects_a_partial_frame(samples: &[f32], backend: StreamBackend) {
    let mut encoder = StreamEncoder::builder()
        .backend(backend)
        .sample_rate(consts::STREAM_SAMPLE_RATE)
        .channels(consts::STREAM_CHANNELS)
        .bit_rate(consts::STREAM_BIT_RATE)
        .timescale(consts::STREAM_SAMPLE_RATE)
        .build()
        .expect("stream encoder");

    let error = encoder.push(&samples[..3]).expect_err("partial frame");

    assert!(matches!(error, EncodeError::InvalidInput(_)), "{error}");
}

fn new_rejects_audio_no_backend_can_carry(backend: StreamBackend) {
    for (sample_rate, channels, timescale) in [
        (0, consts::STREAM_CHANNELS, consts::STREAM_SAMPLE_RATE),
        (consts::STREAM_SAMPLE_RATE, 0, consts::STREAM_SAMPLE_RATE),
        (consts::STREAM_SAMPLE_RATE, consts::STREAM_CHANNELS, 0),
    ] {
        let error = StreamEncoder::builder()
            .backend(backend)
            .sample_rate(sample_rate)
            .channels(channels)
            .bit_rate(consts::STREAM_BIT_RATE)
            .timescale(timescale)
            .build()
            .map(|_| ())
            .expect_err("zero is not audio");

        assert!(matches!(error, EncodeError::InvalidInput(_)), "{error}");
    }
}

#[cfg(feature = "ffmpeg")]
mod ffmpeg {
    use kithara_test_fixtures::unit_fixtures::{encode_saw, trim_silence};
    use kithara_test_utils::kithara;

    use super::consts;

    #[kithara::test(native)]
    fn chunking_does_not_change_the_encoded_stream(encode_saw: Vec<f32>) {
        super::chunking_does_not_change_the_encoded_stream(&encode_saw, consts::FFMPEG_BACKEND);
    }

    #[kithara::test(native)]
    fn timestamps_start_at_zero_and_advance_by_one_frame(encode_saw: Vec<f32>) {
        super::timestamps_start_at_zero_and_advance_by_one_frame(
            &encode_saw,
            consts::FFMPEG_BACKEND,
            consts::FFMPEG_PRIMING_FRAMES,
        );
    }

    #[kithara::test(native)]
    fn a_fractional_timescale_ratio_keeps_durations_on_the_pts_timeline(encode_saw: Vec<f32>) {
        super::a_fractional_timescale_ratio_keeps_durations_on_the_pts_timeline(
            &encode_saw,
            consts::FFMPEG_BACKEND,
            consts::FFMPEG_PRIMING_FRAMES,
        );
    }

    #[test]
    fn new_rejects_a_channel_count_the_encoder_cannot_carry() {
        super::new_rejects_a_channel_count_the_encoder_cannot_carry(consts::FFMPEG_BACKEND);
    }

    #[kithara::test(native)]
    fn push_rejects_a_partial_frame(trim_silence: Vec<f32>) {
        super::push_rejects_a_partial_frame(&trim_silence, consts::FFMPEG_BACKEND);
    }

    #[test]
    fn new_rejects_audio_no_backend_can_carry() {
        super::new_rejects_audio_no_backend_can_carry(consts::FFMPEG_BACKEND);
    }
}

#[cfg(feature = "fdk-aac")]
mod fdk {
    use kithara_test_fixtures::unit_fixtures::{encode_saw, trim_silence};
    use kithara_test_utils::kithara;

    use super::consts;

    #[kithara::test(native)]
    fn native_delay_explains_the_encoded_clock_origin(encode_saw: Vec<f32>) {
        let mut encoder = super::StreamEncoder::builder()
            .backend(consts::FDK_BACKEND)
            .sample_rate(consts::STREAM_SAMPLE_RATE)
            .channels(consts::STREAM_CHANNELS)
            .bit_rate(consts::STREAM_BIT_RATE)
            .timescale(consts::STREAM_SAMPLE_RATE)
            .build()
            .expect("native encoder");
        let delay = encoder
            .encoder_delay_frames()
            .expect("FDK reports its delay");
        let mut units = encoder.push(&encode_saw).expect("push");
        units.extend(encoder.finish().expect("finish"));
        assert_eq!(units.first().expect("encoded audio").pts, 0);
        assert_eq!(
            units
                .iter()
                .map(|unit| u64::from(unit.duration))
                .sum::<u64>(),
            (encode_saw.len() / usize::from(consts::STREAM_CHANNELS)) as u64 + u64::from(delay),
            "AAC begins before source PCM by the native reported delay"
        );
    }

    #[kithara::test(native)]
    fn chunking_does_not_change_the_encoded_stream(encode_saw: Vec<f32>) {
        super::chunking_does_not_change_the_encoded_stream(&encode_saw, consts::FDK_BACKEND);
    }

    #[kithara::test(native)]
    fn timestamps_start_at_zero_and_advance_by_one_frame(encode_saw: Vec<f32>) {
        super::timestamps_start_at_zero_and_advance_by_one_frame(
            &encode_saw,
            consts::FDK_BACKEND,
            consts::FDK_PRIMING_FRAMES,
        );
    }

    #[kithara::test(native)]
    fn a_fractional_timescale_ratio_keeps_durations_on_the_pts_timeline(encode_saw: Vec<f32>) {
        super::a_fractional_timescale_ratio_keeps_durations_on_the_pts_timeline(
            &encode_saw,
            consts::FDK_BACKEND,
            consts::FDK_PRIMING_FRAMES,
        );
    }

    #[test]
    fn new_rejects_a_channel_count_the_encoder_cannot_carry() {
        super::new_rejects_a_channel_count_the_encoder_cannot_carry(consts::FDK_BACKEND);
    }

    #[kithara::test(native)]
    fn push_rejects_a_partial_frame(trim_silence: Vec<f32>) {
        super::push_rejects_a_partial_frame(&trim_silence, consts::FDK_BACKEND);
    }

    #[test]
    fn new_rejects_audio_no_backend_can_carry() {
        super::new_rejects_audio_no_backend_can_carry(consts::FDK_BACKEND);
    }
}
