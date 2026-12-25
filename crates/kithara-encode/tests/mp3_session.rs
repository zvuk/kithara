//! Contract tests for continuous MP3 encoding (`encode-long-mp3-stream`).
//!
//! Fixture provenance: PCM is synthesized in these tests. There is no catalogue
//! or generated host-store fixture. Signals are 44100 Hz stereo `f32`. The
//! bounded-duration cases use a 440 Hz tone at 320000 bps. The impulse case
//! places amplitude 0.9 on both channels at input frame 22050 and silence
//! elsewhere.
//!
//! Sidecar cases reuse the same 320000 bps encode of a 2-second tone. They
//! project three `MixTrackEntry` values, including ASCII title and artist
//! strings that contain quotes, backslashes, and ampersands.
//!
//! Axes are source duration, push partition, sidecar format, and portable
//! profile/parameter rejection. Source duration is 2 s = 88200 frames or
//! 10 s = 441000 frames. Push partition is uniform 1024-frame chunks or
//! ragged 13 / 257 / 1152 / 3000 / 777 frames. Sidecar format is `Cue` or
//! `JsonChapters`. Portable profile/parameter rejection runs on every
//! target including wasm32. Native encode and independent decode run only
//! with `FFmpeg` on non-wasm targets.
//!
//! Coverage includes incremental MPEG packets during `push`. Pending PCM
//! stays bounded by 1152 frames after every push. Coverage also includes
//! u64 input-frame accounting, the Info/`Lavc` header, 4-hour frame-count
//! admission, impulse delay/padding, and deterministic cue and JSON
//! chapter projection. It also includes rejection of invalid MP3
//! profiles, sidecar files, sample rates, and track frames.
//!
//! Numerical thresholds: pending PCM <= 1152 frames. Output bytes stay
//! within +/-15% of the 320 kbps envelope. Decoded audible length stays
//! within 1 frame of the input. Impulse peak stays within 1 output frame.
//! Sidecar `coded_frame` equals `session_frame + encoder_delay_frames`.

use kithara_encode::{
    CodecTiming, ContainerSession, EncodeConfig, EncodeError, EncoderSession, MixSidecarSpec,
    MixTrackEntry, SidecarFormat, project_mix_sidecar,
};
use kithara_stream::{AudioCodec, ContainerFormat};

const CHANNELS: u16 = 2;
const SAMPLE_RATE: u32 = 44_100;

fn sidecar_spec(audio_file: &str, tracks: Vec<MixTrackEntry>) -> MixSidecarSpec {
    MixSidecarSpec::builder()
        .format(SidecarFormat::Cue)
        .audio_file(audio_file.to_owned())
        .tracks(tracks)
        .build()
}

fn track(session_frame: u64) -> MixTrackEntry {
    MixTrackEntry::builder()
        .session_frame(session_frame)
        .build()
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn mp3_validation_rejects_invalid_profiles_and_parameters() {
    let mp3_wav = EncodeConfig::builder()
        .codec(AudioCodec::Mp3)
        .container(ContainerFormat::Wav)
        .sample_rate(SAMPLE_RATE)
        .channels(CHANNELS)
        .bit_rate(320_000)
        .build();
    let pcm_mpeg = EncodeConfig::builder()
        .codec(AudioCodec::Pcm)
        .container(ContainerFormat::MpegAudio)
        .sample_rate(SAMPLE_RATE)
        .channels(CHANNELS)
        .build();
    for (cfg, expected) in [
        (&mp3_wav, ContainerFormat::Wav),
        (&pcm_mpeg, ContainerFormat::MpegAudio),
    ] {
        assert!(
            matches!(EncoderSession::new(cfg), Err(EncodeError::UnsupportedContainer(c)) if c == expected)
        );
        assert!(
            matches!(ContainerSession::new(cfg), Err(EncodeError::UnsupportedContainer(c)) if c == expected)
        );
    }

    let mp3_cfg = |rate, ch, br| {
        EncodeConfig::builder()
            .codec(AudioCodec::Mp3)
            .container(ContainerFormat::MpegAudio)
            .sample_rate(rate)
            .channels(ch)
            .bit_rate(br)
            .build()
    };
    for (rate, ch, br) in [
        (44_000, CHANNELS, 320_000),
        (SAMPLE_RATE, 3, 320_000),
        (SAMPLE_RATE, CHANNELS, 0),
    ] {
        let cfg = mp3_cfg(rate, ch, br);
        assert!(matches!(
            EncoderSession::new(&cfg),
            Err(EncodeError::InvalidInput(_))
        ));
        assert!(matches!(
            ContainerSession::new(&cfg),
            Err(EncodeError::InvalidInput(_))
        ));
    }

    let container =
        ContainerSession::new(&mp3_cfg(SAMPLE_RATE, CHANNELS, 320_000)).expect("mpeg container");
    assert!(matches!(
        container.finish(),
        Err(EncodeError::InvalidInput(_))
    ));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn sidecar_validation_rejects_unsorted_or_out_of_range_tracks() {
    let timing = CodecTiming::builder().input_frames(1_000).build();
    for (spec, rate) in [
        (sidecar_spec("", vec![track(0)]), SAMPLE_RATE),
        (sidecar_spec("mix.mp3", vec![track(0)]), 0),
        (
            sidecar_spec("mix.mp3", vec![track(400), track(100)]),
            SAMPLE_RATE,
        ),
        (sidecar_spec("mix.mp3", vec![track(1_001)]), SAMPLE_RATE),
    ] {
        assert!(matches!(
            project_mix_sidecar(&spec, rate, timing),
            Err(EncodeError::InvalidInput(_))
        ));
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
mod mp3_native {
    use std::io::Cursor;

    use kithara_decode::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory};
    use kithara_encode::{
        CodecTiming, ContainerSession, ContainerWrite, EncodeConfig, EncoderSession,
        MixSidecarSpec, MixTrackEntry, SidecarFormat, project_mix_sidecar,
    };
    use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };

    use super::{CHANNELS, SAMPLE_RATE};

    fn mp3_config() -> EncodeConfig {
        EncodeConfig::builder()
            .codec(AudioCodec::Mp3)
            .container(ContainerFormat::MpegAudio)
            .sample_rate(SAMPLE_RATE)
            .channels(CHANNELS)
            .bit_rate(320_000)
            .build()
    }

    const BIT_RATE: u64 = 320_000;
    const TWO_SECONDS: usize = 88_200;
    const TEN_SECONDS: usize = 441_000;
    const IMPULSE_FRAME: usize = 22_050;
    const UNIFORM_FRAMES: usize = 1_024;
    const RAGGED_FRAMES: [usize; 5] = [13, 257, 1_152, 3_000, 777];
    const FOUR_HOURS_FRAMES: u64 = 4 * 3_600 * 44_100;
    const MPEG_FRAME: usize = 1_152;
    const SIZE_SLACK_PERCENT: u64 = 15;

    struct EncodedMp3 {
        bytes: Vec<u8>,
        timing: CodecTiming,
        writes_during_push: usize,
    }

    fn apply_all(writes: impl IntoIterator<Item = ContainerWrite>, output: &mut Vec<u8>) -> usize {
        let mut written = 0_usize;
        for write in writes {
            written = written.saturating_add(write.bytes.len());
            let offset = usize::try_from(write.offset).expect("test offset fits usize");
            let end = offset
                .checked_add(write.bytes.len())
                .expect("test write end fits usize");
            output.resize(output.len().max(end), 0);
            output[offset..end].copy_from_slice(&write.bytes);
        }
        written
    }

    fn tone(frames: usize) -> Vec<f32> {
        let channels = usize::from(CHANNELS);
        let mut samples = Vec::with_capacity(frames.saturating_mul(channels));
        for frame in 0..frames {
            let frame_in_sec = u16::try_from(frame % 44_100).expect("mod 44100 fits u16");
            let phase = core::f32::consts::TAU * 440.0 * f32::from(frame_in_sec) / 44_100.0;
            let sample = 0.25 * phase.sin();
            samples.push(sample);
            samples.push(sample);
        }
        samples
    }

    fn impulse_signal() -> Vec<f32> {
        let mut samples = vec![0.0_f32; TWO_SECONDS.saturating_mul(usize::from(CHANNELS))];
        let offset = IMPULSE_FRAME.saturating_mul(usize::from(CHANNELS));
        samples[offset] = 0.9;
        samples[offset + 1] = 0.9;
        samples
    }

    fn encode_partitioned(samples: &[f32], chunk_frames: &[usize]) -> EncodedMp3 {
        let config = mp3_config();
        let channels = usize::from(CHANNELS);
        let mut encoder = EncoderSession::new(&config).expect("native MP3 encoder");
        let mut container = ContainerSession::new(&config).expect("MPEG audio container");

        let mut output = Vec::new();
        let mut writes_during_push = 0_usize;
        let mut frame = 0_usize;
        let total_frames = samples.len() / channels;
        let mut pattern_index = 0_usize;
        while frame < total_frames {
            let take = chunk_frames[pattern_index % chunk_frames.len()].min(total_frames - frame);
            let start = frame.saturating_mul(channels);
            let end = start.saturating_add(take.saturating_mul(channels));
            for unit in encoder.push(&samples[start..end]).expect("push MP3 PCM") {
                writes_during_push = writes_during_push.saturating_add(apply_all(
                    container.push(unit).expect("write MPEG payload"),
                    &mut output,
                ));
            }
            assert!(
                encoder.pending_pcm_frames() <= MPEG_FRAME,
                "pending PCM {} exceeded {MPEG_FRAME}",
                encoder.pending_pcm_frames(),
            );
            frame = frame.saturating_add(take);
            pattern_index = pattern_index.saturating_add(1);
        }

        let finished = encoder.finish_with_timing().expect("finish MP3 encoder");
        for unit in finished.units {
            apply_all(container.push(unit).expect("write MPEG tail"), &mut output);
        }
        let done = container
            .finish_with_timing(finished.timing)
            .expect("finish MPEG container");
        apply_all(done.writes, &mut output);
        output.truncate(usize::try_from(done.final_len).expect("test length fits usize"));
        EncodedMp3 {
            bytes: output,
            timing: finished.timing,
            writes_during_push,
        }
    }

    fn decode_left_channel(bytes: Vec<u8>, timing: CodecTiming) -> Vec<f32> {
        let mut decoder = DecoderFactory::create_from_media_info(
            Cursor::new(bytes),
            &MediaInfo::builder()
                .codec(AudioCodec::Mp3)
                .container(ContainerFormat::MpegAudio)
                .build(),
            DecoderConfig::<kithara_resampler::NoResamplerBackend, TestPools>::builder()
                .pools(pools())
                .backend(DecoderBackend::Symphonia)
                .gapless(false)
                .build(),
        )
        .expect("create the MPEG MP3 decoder");

        let mut left = Vec::new();
        let mut gapless = decoder.gapless_profile(Some(AudioCodec::Mp3)).gapless();
        while let DecoderChunkOutcome::Chunk(chunk) = decoder.next_chunk().expect("decode chunk") {
            if gapless.is_none() {
                gapless = decoder.gapless_profile(Some(AudioCodec::Mp3)).gapless();
            }
            let channels = usize::from(chunk.spec().channels());
            left.extend(chunk.samples.iter().step_by(channels).copied());
        }
        if gapless.is_none() {
            gapless = decoder.gapless_profile(Some(AudioCodec::Mp3)).gapless();
        }

        let decoded_frames = left.len();
        let (start, end) = gapless.map_or_else(
            || {
                let start =
                    usize::try_from(timing.encoder_delay_frames).expect("encoder delay fits usize");
                let trailing = usize::try_from(timing.trailing_padding_frames)
                    .expect("trailing padding fits usize");
                (start, decoded_frames.saturating_sub(trailing))
            },
            |info| {
                let start = usize::try_from(info.leading_frames).expect("leading frames fit usize");
                let trailing =
                    usize::try_from(info.trailing_frames).expect("trailing frames fit usize");
                (start, decoded_frames.saturating_sub(trailing))
            },
        );
        left[start.min(decoded_frames)..end.min(decoded_frames)].to_vec()
    }

    fn total_audible_frames(timing: CodecTiming) -> u64 {
        timing.encoded_frames.saturating_sub(
            u64::from(timing.encoder_delay_frames)
                .saturating_add(u64::from(timing.trailing_padding_frames)),
        )
    }

    fn peak_index(samples: &[f32]) -> usize {
        samples
            .iter()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.abs().total_cmp(&right.abs()))
            .map(|(index, _)| index)
            .expect("decoded left channel is non-empty")
    }

    fn assert_size_envelope(bytes: usize, frames: u64) {
        let expected = frames
            .saturating_mul(BIT_RATE)
            .saturating_div(u64::from(SAMPLE_RATE))
            .saturating_div(8);
        let slack = expected
            .saturating_mul(SIZE_SLACK_PERCENT)
            .saturating_div(100);
        let actual = u64::try_from(bytes).expect("output length fits u64");
        assert!(
            actual >= expected.saturating_sub(slack) && actual <= expected.saturating_add(slack),
            "MP3 size {actual} is outside envelope for {frames} frames"
        );
    }

    fn assert_mpeg_header(bytes: &[u8]) {
        assert!(bytes.len() >= 2 && bytes[0] == 0xff && (bytes[1] & 0xe0) == 0xe0);
        assert!(bytes.windows(4).any(|window| window == b"Info"));
        assert!(bytes.windows(9).any(|window| window == b"Lavc     "));
    }

    #[kithara::test(timeout(Long))]
    fn continuous_mp3_remains_bounded_with_source_length() {
        let config = mp3_config();
        let container = ContainerSession::new(&config).expect("MPEG audio container");
        container
            .validate_frame_count(FOUR_HOURS_FRAMES)
            .expect("MPEG audio accepts four hours of 44.1 kHz frames");

        for frames in [TWO_SECONDS, TEN_SECONDS] {
            let samples = tone(frames);
            let encoded = encode_partitioned(&samples, &RAGGED_FRAMES);
            let total_frames = u64::try_from(frames).expect("frame count fits u64");

            assert!(
                encoded.writes_during_push > 0,
                "MPEG packets must arrive during push before finish"
            );
            assert_eq!(encoded.timing.input_frames, total_frames);
            assert_eq!(encoded.timing.bit_rate, Some(BIT_RATE));
            assert_eq!(total_audible_frames(encoded.timing), total_frames);
            assert_mpeg_header(&encoded.bytes);
            assert_size_envelope(encoded.bytes.len(), total_frames);
        }
    }

    #[kithara::test]
    fn mp3_impulse_at_transition_boundary_decodes_with_exact_delay_and_padding() {
        let samples = impulse_signal();
        let total_frames = u64::try_from(TWO_SECONDS).expect("frame count fits u64");
        let uniform = encode_partitioned(&samples, &[UNIFORM_FRAMES]);
        let ragged = encode_partitioned(&samples, &RAGGED_FRAMES);

        let one_sec = encode_partitioned(&tone(44_100), &[UNIFORM_FRAMES]);
        assert_eq!(one_sec.timing.input_frames, 44_100);
        assert_eq!(one_sec.timing.encoder_delay_frames, 1_105);
        assert_eq!(one_sec.timing.trailing_padding_frames, 875);
        assert_eq!(total_audible_frames(one_sec.timing), 44_100);

        for encoded in [&uniform, &ragged] {
            assert!(encoded.timing.encoder_delay_frames > 0);
            assert!(encoded.timing.trailing_padding_frames > 0);
            assert_eq!(total_audible_frames(encoded.timing), total_frames);

            let decoded = decode_left_channel(encoded.bytes.clone(), encoded.timing);
            let decoded_frames = u64::try_from(decoded.len()).expect("decoded frames fit u64");
            assert!(
                decoded_frames.abs_diff(total_frames) <= 1,
                "decoded audible frames {decoded_frames} differ from {total_frames}"
            );

            let peak = peak_index(&decoded);
            assert!(
                peak.abs_diff(IMPULSE_FRAME) <= 1,
                "impulse peak {peak} differs from {IMPULSE_FRAME}"
            );
        }
    }

    fn sidecar_tracks() -> Vec<MixTrackEntry> {
        vec![
            MixTrackEntry::builder()
                .session_frame(0)
                .title("Intro \"A\"".to_owned())
                .artist("DJ \\ Mix".to_owned())
                .build(),
            MixTrackEntry::builder()
                .session_frame(22_050)
                .title("Peak & Hold".to_owned())
                .artist("A&B".to_owned())
                .build(),
            MixTrackEntry::builder()
                .session_frame(66_150)
                .title("Outro".to_owned())
                .artist("Live/Set".to_owned())
                .build(),
        ]
    }

    fn start_ms(session_frame: u64) -> u128 {
        u128::from(session_frame)
            .saturating_mul(1_000)
            .saturating_div(u128::from(SAMPLE_RATE))
    }

    #[kithara::test]
    fn sidecar_projection_aligns_with_encoded_mp3_timing() {
        let encoded = encode_partitioned(&tone(TWO_SECONDS), &RAGGED_FRAMES);
        let tracks = sidecar_tracks();
        let cue_spec = MixSidecarSpec::builder()
            .format(SidecarFormat::Cue)
            .audio_file("mix.mp3".to_owned())
            .mix_title("Night Mix".to_owned())
            .mix_performer("Kithara".to_owned())
            .tracks(tracks.clone())
            .build();
        let json_spec = MixSidecarSpec::builder()
            .format(SidecarFormat::JsonChapters)
            .audio_file("mix.mp3".to_owned())
            .mix_title("Night Mix".to_owned())
            .mix_performer("Kithara".to_owned())
            .tracks(tracks.clone())
            .build();

        let cue = project_mix_sidecar(&cue_spec, SAMPLE_RATE, encoded.timing).expect("cue sidecar");
        let cue_again =
            project_mix_sidecar(&cue_spec, SAMPLE_RATE, encoded.timing).expect("cue sidecar again");
        assert_eq!(cue, cue_again);
        assert!(cue.contains("FILE \"mix.mp3\" MP3"));
        assert!(cue.contains(&format!(
            "REM ENCODER_DELAY_FRAMES {}",
            encoded.timing.encoder_delay_frames
        )));

        let json =
            project_mix_sidecar(&json_spec, SAMPLE_RATE, encoded.timing).expect("JSON chapters");
        let json_again = project_mix_sidecar(&json_spec, SAMPLE_RATE, encoded.timing)
            .expect("JSON chapters again");
        assert_eq!(json, json_again);

        for track in &tracks {
            let coded = track
                .session_frame
                .checked_add(u64::from(encoded.timing.encoder_delay_frames))
                .expect("coded frame fits u64");
            assert!(cue.contains(&format!("REM AUDIBLE_FRAME {}", track.session_frame)));
            assert!(cue.contains(&format!("REM CODED_FRAME {coded}")));
            assert!(json.contains(&format!("\"audible_frame\": {}", track.session_frame)));
            assert!(json.contains(&format!("\"coded_frame\": {coded}")));
            assert!(json.contains(&format!("\"start_ms\": {}", start_ms(track.session_frame))));
            if let Some(title) = &track.title {
                let escaped = title.replace('\\', "\\\\").replace('"', "\\\"");
                assert!(cue.contains(&format!("TITLE \"{escaped}\"")));
                assert!(json.contains(&format!("\"title\": \"{escaped}\"")));
            }
            if let Some(artist) = &track.artist {
                let escaped = artist.replace('\\', "\\\\").replace('"', "\\\"");
                assert!(cue.contains(&format!("PERFORMER \"{escaped}\"")));
                assert!(json.contains(&format!("\"artist\": \"{escaped}\"")));
            }
        }
    }
}
