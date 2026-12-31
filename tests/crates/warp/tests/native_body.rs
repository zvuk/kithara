use ::kithara::warp::StretchKind;
use kithara_integration_tests::kithara;
use kithara_test_utils::{TestTempDir, temp_dir};

use super::{
    speed_change::onsets,
    tempo_ride::{
        self, BEAT_TOLERANCE, CHANGES, CHANNELS, SAMPLE_RATE, Take, Timing, capture, field,
        revision,
    },
};

fn boundary(take: &Take, from: u64, to: u64) -> usize {
    let at = take
        .consumed
        .iter()
        .position(|event| event.field("render_revision") == Some(to))
        .expect("region reached the device");
    let previous = &take.consumed[at.checked_sub(1).expect("preceding warped region")];
    let next = &take.consumed[at];
    assert_eq!(
        previous.field("render_revision"),
        Some(from),
        "preceding region"
    );
    assert!(
        field(previous, "output_end").abs_diff(field(next, "output_start")) <= 1,
        "region output seam loses no frame"
    );
    assert!(
        field(previous, "source_end").abs_diff(field(next, "source_start")) <= 1,
        "region source seam stays within one frame"
    );
    field(next, "output_start")
}

fn unity_reference(take: &Take) -> Vec<Option<[f32; CHANNELS]>> {
    let end = take
        .consumed
        .iter()
        .map(|event| field(event, "source_end"))
        .max()
        .expect("unity source coverage");
    let mut reference = vec![None; end];
    for event in &take.consumed {
        let output = field(event, "output_start")..field(event, "output_end");
        let source = field(event, "source_start")..field(event, "source_end");
        assert_eq!(output.len(), source.len(), "control stays at native unity");
        let samples = take.pcm[output.start * CHANNELS..output.end * CHANNELS]
            .as_chunks::<CHANNELS>()
            .0;
        for (frame, samples) in source.zip(samples) {
            reference[frame] = Some(*samples);
        }
    }
    reference
}

fn assert_body(control: &Take, candidate: &Take) {
    let [intro, body_revision, outro] = CHANGES.map(|(_, speed)| revision(candidate, speed));
    let first = boundary(candidate, intro, body_revision);
    let last = boundary(candidate, body_revision, outro);
    let interior = first + SAMPLE_RATE / 2..last;
    assert!(
        interior.len() >= SAMPLE_RATE * 2,
        "two-second settled unity body"
    );
    let reference = unity_reference(control);
    let mut next = interior.start;
    for event in &candidate.consumed {
        let output = field(event, "output_start")..field(event, "output_end");
        let start = output.start.max(interior.start);
        let end = output.end.min(interior.end);
        if start >= end {
            continue;
        }
        assert_eq!(start, next, "unity output must be contiguous");
        next = end;
        assert_eq!(event.field("render_revision"), Some(body_revision));
        assert_eq!(
            output.len(),
            field(event, "source_end") - field(event, "source_start")
        );
        for frame in start..end {
            let source = field(event, "source_start") + frame - output.start;
            let expected = reference[source].expect("control covers the exact body source");
            let actual = &candidate.pcm[frame * CHANNELS..(frame + 1) * CHANNELS];
            assert_eq!(
                actual[0].to_bits(),
                expected[0].to_bits(),
                "left source frame {source}"
            );
            assert_eq!(
                actual[1].to_bits(),
                expected[1].to_bits(),
                "right source frame {source}"
            );
        }
    }
    assert_eq!(next, interior.end, "no uncovered body frames");
    assert_body_beats(control, candidate, interior);
}

fn assert_body_beats(control: &Take, candidate: &Take, interior: std::ops::Range<usize>) {
    let heard = onsets(&candidate.pcm);
    let mut checked = 0;
    for beat in onsets(&control.pcm) {
        let event = control
            .consumed
            .iter()
            .find(|event| {
                (field(event, "output_start")..field(event, "output_end")).contains(&beat.frame)
            })
            .expect("control beat source mapping");
        let source = field(event, "source_start") + beat.frame - field(event, "output_start");
        let Some(event) = candidate.consumed.iter().find(|event| {
            (field(event, "source_start")..field(event, "source_end")).contains(&source)
                && interior.contains(&field(event, "output_start"))
        }) else {
            continue;
        };
        let expected = field(event, "output_start") + source - field(event, "source_start");
        let actual = heard
            .iter()
            .min_by_key(|beat| beat.frame.abs_diff(expected))
            .expect("candidate body beats")
            .frame;
        assert!(
            actual.abs_diff(expected) <= BEAT_TOLERANCE,
            "held-out body beat: {actual} vs {expected}"
        );
        checked += 1;
    }
    assert!(
        checked >= 3,
        "three held-out body beats required, got {checked}"
    );
}

#[kithara::test(tokio, multi_thread, serial, timeout(Heavy), hang_timeout_secs(5))]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(all(not(android), not(all(target_os = "windows", target_env = "msvc")))))]
async fn native_unity_body_between_warped_edges_keeps_source_pcm_and_beats(
    temp_dir: TestTempDir,
    #[case] backend: StretchKind,
) {
    let control = capture(&temp_dir, backend, Timing::Control).await;
    let candidate = capture(&temp_dir, backend, Timing::Next).await;
    assert_body(&control, &candidate);
    tempo_ride::check(backend, &candidate);
}

#[kithara::test(tokio, multi_thread, serial, timeout(Heavy), hang_timeout_secs(5))]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(all(not(android), not(all(target_os = "windows", target_env = "msvc")))))]
async fn scheduled_keylock_changes_reach_the_admitted_session_frame(
    temp_dir: TestTempDir,
    #[case] backend: StretchKind,
) {
    let control = capture(&temp_dir, backend, Timing::Control).await;
    let take = capture(&temp_dir, backend, Timing::Scheduled).await;
    assert_body(&control, &take);
    tempo_ride::check(backend, &take);
}
