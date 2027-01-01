use std::io::Cursor;

use clap::{Parser, error::ErrorKind};

use super::{Args, Batch};

#[kithara::test(feature = "symphonia")]
fn decoder_selection_is_local_to_the_batch() {
    use kithara::decode::DecoderBackend;

    let pinned = Args::try_parse_from(["analyze", "--symphonia", "-"]).expect("pinned");
    assert_eq!(super::decoder_backend(&pinned), DecoderBackend::Symphonia);
    let ordinary = Args::try_parse_from(["analyze", "-"]).expect("default");
    assert_eq!(super::decoder_backend(&ordinary), DecoderBackend::default());
}

#[kithara::test]
fn identifiers_come_from_local_and_url_file_stems() {
    let args = Args::try_parse_from(["analyze", "a/one.mp3", "https://host/b/two.flac?token=x"])
        .expect("arguments");
    let batch = Batch::try_new(args, Cursor::new("")).expect("valid sources");
    assert_eq!(
        batch
            .tracks
            .iter()
            .map(|track| track.id.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    assert_eq!(batch.args.waveform_fold.get(), 1);
}

#[kithara::test]
fn stdin_records_preserve_ids_and_sources() {
    let args = Args::try_parse_from(["analyze", "-"]).expect("arguments");
    let batch = Batch::try_new(args, Cursor::new("{\"id\":\"t1\",\"src\":\"https://host/1.mp3\"}\n{\"id\":\"t2\",\"src\":\"/music/2.flac\"}\n")).expect("valid records");
    assert_eq!(batch.tracks[0].id, "t1");
    assert_eq!(batch.tracks[1].src, "/music/2.flac");
}

#[kithara::test]
fn duplicates_name_both_sources_before_work() {
    let args = Args::try_parse_from(["analyze", "a/one.mp3", "b/one.flac"]).expect("arguments");
    let error = Batch::try_new(args, Cursor::new("")).expect_err("duplicate id");
    assert_eq!(error.kind(), ErrorKind::ValueValidation);
    let message = error.to_string();
    assert!(message.contains("a/one.mp3"));
    assert!(message.contains("b/one.flac"));
}

#[kithara::test]
fn malformed_stdin_names_the_line() {
    for invalid in [
        "not json",
        "{}",
        "{\"id\":3,\"src\":\"x\"}",
        "{\"id\":\"x\",\"src\":false}",
    ] {
        let args = Args::try_parse_from(["analyze", "-"]).expect("arguments");
        let input = format!("{{\"id\":\"ok\",\"src\":\"ok.wav\"}}\n{invalid}\n");
        let error = Batch::try_new(args, Cursor::new(input)).expect_err("malformed line");
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
        assert!(error.to_string().contains("line 2"));
    }
}

#[kithara::test]
fn invalid_options_are_usage_errors() {
    for options in [
        ["--artifacts", "spectrogram"],
        ["--format", "binary"],
        ["--waveform-fold", "0"],
        ["--jobs", "0"],
        ["--energy-step-ms", "0"],
        ["--cuda-batch-size", "0"],
        ["--beat-backend", "tpu"],
    ] {
        assert!(Args::try_parse_from(["analyze", "one.wav", options[0], options[1]]).is_err());
    }
}

#[kithara::test]
fn default_artifacts_include_energy_loudness_and_bounds() {
    let args = Args::try_parse_from(["analyze", "one.wav"]).expect("arguments");
    assert_eq!(
        args.artifacts,
        [
            super::Artifact::Waveform,
            super::Artifact::Beat,
            super::Artifact::Key,
            super::Artifact::Energy,
            super::Artifact::Loudness,
            super::Artifact::Bounds,
        ]
    );
    assert_eq!(args.energy_step_ms.get(), 250);
    assert!(!args.include_raw_beats);
    assert_eq!(super::energy_windows(args.energy_step_ms).get(), 4);
}

#[kithara::test]
fn energy_step_snaps_to_a_multiple_of_sixty_four_milliseconds() {
    use std::num::NonZeroU32;

    for (step, windows) in [(1, 1), (32, 1), (64, 1), (96, 2), (250, 4), (256, 4)] {
        assert_eq!(
            super::energy_windows(NonZeroU32::new(step).expect("step")).get(),
            windows
        );
    }
}

#[kithara::test]
fn empty_artifacts_are_a_usage_error() {
    if let Ok(args) = Args::try_parse_from(["analyze", "--artifacts", "", "one.wav"]) {
        let error = Batch::try_new(args, Cursor::new("")).expect_err("empty artifacts");
        assert_eq!(error.kind(), ErrorKind::ValueValidation);
    }
}

#[cfg(not(feature = "beat-cuda"))]
#[kithara::test]
fn cuda_backend_requires_the_beat_cuda_feature() {
    let args =
        Args::try_parse_from(["analyze", "--beat-backend", "cuda", "one.wav"]).expect("arguments");
    let error = Batch::try_new(args, Cursor::new("")).expect_err("cuda without feature");
    assert_eq!(error.kind(), ErrorKind::ValueValidation);
    assert!(error.to_string().contains("beat-cuda"));
}

#[kithara::test]
fn stdin_identifiers_are_single_file_names() {
    for id in ["", ".", "..", "../outside", "nested/name", "nested\\name"] {
        let args = Args::try_parse_from(["analyze", "-"]).expect("arguments");
        let line = serde_json::json!({"id": id, "src": "one.wav"}).to_string();
        assert!(Batch::try_new(args, Cursor::new(line)).is_err());
    }
}
