use super::{Bool, Fixture, Reads, Scalar, Stereo, Text, Walk, kithara};

#[kithara::test]
fn recorder_keeps_one_timer_and_post_gain_levels_without_broadcast() {
    let mut fixture = Fixture::new(["+0.0%", "+0.0%"]);
    let mut shown = fixture.shown();
    shown.recording.elapsed = "00:01:15".to_owned();
    shown.recording.bytes_written = 14_400_044;
    shown.recording.peaks = [0.25, 1.0];
    shown.recording.clipped = true;
    shown.recording.pre_gain = 2.0;
    for active in [false, true] {
        shown.recording.is_recording = active;
        for hidden in [false, true] {
            if fixture.modules.is_on("master") == hidden {
                fixture.modules.toggle("master");
            }
            let root = fixture.root(&shown);
            let reads = Walk::new(&root);
            assert_eq!(reads.get("broadcast.hidden"), Some(Bool(true)));
            assert_eq!(reads.get("recording.active"), Some(Bool(active)));
            assert_eq!(reads.get("recording.idle"), Some(Bool(!active)));
            assert_eq!(reads.get("recording.clipped"), Some(Bool(true)));
            let time = if active { "00:01:15" } else { "—" };
            let action = if active { "00:01:15" } else { "REC" };
            let size = if active { "14.4 MB" } else { "— MB" };
            assert_eq!(reads.get("recording.timer"), Some(Text(time)));
            assert_eq!(reads.get("recording.action"), Some(Text(action)));
            assert_eq!(reads.get("recording.size"), Some(Text(size)));
            let Some(Stereo(levels)) = reads.get("recording.levels") else {
                panic!("the recorder must publish both channels");
            };
            assert_eq!(
                [levels.l, levels.r],
                if active { [0.25, 1.0] } else { [0.0; 2] }
            );
        }
    }
}

#[kithara::test]
fn recording_gain_uses_symmetric_decibel_travel() {
    use crate::gui::reads::RecordingGain;

    let fixture = Fixture::new(["+0.0%", "+0.0%"]);
    let mut shown = fixture.shown();
    for (travel, gain, caption) in [
        (0.0, 0.251_188_64, "−12 dB"),
        (0.5, 1.0, "0 dB"),
        (1.0, 3.981_071_7, "+12 dB"),
    ] {
        let applied = RecordingGain::amplitude(travel).expect("the pointer is in range");
        assert!((applied - gain).abs() < 1e-6);
        shown.recording.pre_gain = applied;
        let root = fixture.root(&shown);
        let reads = Walk::new(&root);
        assert_eq!(reads.get("recording.gain_caption"), Some(Text(caption)));
        assert!(matches!(
            reads.get("recording.gain_travel"),
            Some(Scalar(value)) if (value - travel).abs() < 1e-6
        ));
    }
    for invalid in [-1.0, 1.1, f64::NAN, f64::INFINITY] {
        assert!(RecordingGain::amplitude(invalid).is_none());
    }
}
