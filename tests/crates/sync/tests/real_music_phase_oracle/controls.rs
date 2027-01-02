use std::f32::consts::TAU;

use kithara_integration_tests::{
    cochlea::{
        host_beat_alignment_failures, marked_synchronization_failures,
        phase::{Percussion, Verdict},
        synchronization_failures,
    },
    kithara,
};
use kithara_test_fixtures::integration_fixtures::cochlea_pulses;
use num_traits::AsPrimitive;

use super::deck::ControlDeck;

fn hat_pulse_train(rate: u32) -> Vec<f32> {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let lead = rate_frames / 4;
    let period = rate_frames / 2;
    let width = rate_frames / 50;
    let rate_f32: f32 = rate.as_();
    let width_f32: f32 = width.as_();
    let mut samples = vec![0.0_f32; lead + period * 6];
    for beat in 0..6_usize {
        let start = lead + beat * period;
        let amplitude = if beat.is_multiple_of(4) { 0.9 } else { 0.7 };
        for (offset, sample) in samples[start..start + width].iter_mut().enumerate() {
            let offset_f32: f32 = offset.as_();
            let phase = TAU * 16_000.0 * offset_f32 / rate_f32;
            *sample = amplitude * phase.cos() * (1.0 - offset_f32 / width_f32);
        }
    }
    samples
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_known_shifts_reject_twenty_ms_half_one_and_two_beats(#[case] rate: u32) {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let twenty_ms = rate_frames / 50;
    let half_beat = rate_frames / 4;
    let one_beat = rate_frames / 2;
    let two_beats = rate_frames;
    let one_ms = u64::from(rate) / 1000;
    let tolerance = u64::from(rate) / 500;
    let mutual_limit = u64::from(rate) * 15 / 1000;

    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = ControlDeck::new(rate, profile, 16);
        reference.render(0);
        let [aligned, auto_twin] = reference.check_with_twin(&reference);
        assert!(aligned.complete, "{profile:?} {rate}: {aligned:?}");
        assert_eq!(aligned.windows[0].verdict, Verdict::Passed);
        assert!(aligned.windows[0].sides[0].p95.is_some_and(|p| p <= one_ms));
        assert!(aligned.windows[0].sides[1].p95.is_some_and(|p| p <= one_ms));
        assert_eq!(aligned.windows[0].mutual_p95, Some(0));
        assert!(aligned.discriminates_20ms(&auto_twin));

        let mut shifted_20ms = ControlDeck::new(rate, profile, 16);
        shifted_20ms.render(twenty_ms);
        let report = reference.check(&shifted_20ms);
        assert!(!report.complete, "{profile:?} +20ms: {report:?}");
        let window = &report.windows[0];
        assert_eq!(window.verdict, Verdict::Failed);
        assert_eq!(window.sides[0].offsets.len(), 8);
        assert_eq!(window.sides[1].offsets.len(), 8);
        let expected_delay = i64::try_from(twenty_ms).expect("delay fits i64");
        for &offset in &window.sides[1].offsets {
            assert!(
                offset.abs_diff(expected_delay) <= tolerance,
                "{profile:?} {rate}: offset {offset} vs {expected_delay}"
            );
        }
        assert!(window.mutual_p95.is_some_and(|p| p > mutual_limit));
        assert!(aligned.discriminates_20ms(&report));

        let both_shifted = shifted_20ms.check(&shifted_20ms);
        assert!(!both_shifted.complete, "{profile:?} both +20ms");
        assert_eq!(both_shifted.windows[0].verdict, Verdict::Failed);
        assert_eq!(both_shifted.windows[0].mutual_p95, Some(0));
        for side in &both_shifted.windows[0].sides {
            assert_eq!(side.offsets.len(), 8);
            for &offset in &side.offsets {
                assert!(offset.abs_diff(expected_delay) <= tolerance);
            }
        }

        for delay in [half_beat, one_beat, two_beats] {
            let mut shifted = ControlDeck::new(rate, profile, 16);
            shifted.render(delay);
            let report = reference.check(&shifted);
            assert!(!report.complete, "{profile:?} delay={delay}: {report:?}");
            assert!(
                matches!(report.windows[0].verdict, Verdict::Indeterminate(_)),
                "{profile:?} delay={delay}: {:?}",
                report.windows[0].verdict
            );
            assert!(!aligned.discriminates_20ms(&report));
        }
    }
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_wrong_octave_controls_reject_half_and_double_tempo(#[case] rate: u32) {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let beat = rate_frames / 2;

    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = ControlDeck::new(rate, profile, 16);
        reference.render(0);
        let aligned = reference.check(&reference);
        assert!(aligned.complete);

        for (period, expected_candidates) in [(beat * 4, 4_usize), (beat, 15_usize)] {
            let mut octave = ControlDeck::new(rate, profile, 16);
            for at in (beat..octave.pcm.len()).step_by(period) {
                octave.percussion(at);
            }
            let report = reference.check(&octave);
            assert!(!report.complete, "{profile:?} period={period}: {report:?}");
            assert_eq!(
                report.windows[0].sides[1].candidates.len(),
                expected_candidates,
                "{profile:?} period={period}"
            );
            assert!(matches!(
                report.windows[0].verdict,
                Verdict::Indeterminate(_)
            ));
            assert!(!aligned.discriminates_20ms(&report));
        }
    }
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_offbeat_hats_and_antiphase_controls(#[case] rate: u32) {
    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = ControlDeck::new(rate, profile, 16);
        reference.render(0);

        let mut hats_only = ControlDeck::new(rate, profile, 16);
        hats_only.hats();
        let report = reference.check(&hats_only);
        assert!(!report.complete, "{profile:?} hats only");
        assert!(report.windows[0].sides[1].candidates.is_empty());
        assert!(matches!(
            report.windows[0].verdict,
            Verdict::Indeterminate(_)
        ));

        let mut with_hats = ControlDeck::new(rate, profile, 16);
        with_hats.render(0);
        with_hats.hats();
        let [aligned, twin] = reference.check_with_twin(&with_hats);
        assert!(aligned.complete, "{profile:?} aligned with hats");
        assert!(aligned.discriminates_20ms(&twin));

        let mut inverted_stereo = ControlDeck::new(rate, profile, 16);
        inverted_stereo.render(0);
        for frame in &mut inverted_stereo.pcm {
            frame[1] = -frame[0];
        }
        let report = reference.check(&inverted_stereo);
        assert!(!report.complete, "{profile:?} inverted stereo");
        assert!(!report.windows[0].sides[1].inverted.is_empty());
        assert_eq!(
            report.windows[0].verdict,
            Verdict::Indeterminate("inverted stereo in attack search")
        );
    }

    let mut kick_ref = ControlDeck::new(rate, Percussion::Kick, 16);
    kick_ref.render(0);
    let mut antiphase_kick = ControlDeck::new(rate, Percussion::Kick, 16);
    antiphase_kick.render(0);
    for frame in &mut antiphase_kick.pcm {
        *frame = [-frame[0], -frame[1]];
    }
    let report = kick_ref.check(&antiphase_kick);
    assert!(!report.complete);
    assert!(
        report.windows[0]
            .min_kick_correlation
            .is_some_and(|corr| corr < -0.9)
    );
    assert_eq!(
        report.windows[0].verdict,
        Verdict::Indeterminate("opposite kick polarity across decks")
    );
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_laid_back_snare_sparse_and_missing_context(#[case] rate: u32) {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let laid_back_frames = rate_frames * 12 / 1000;
    let laid_back_i64 = i64::try_from(laid_back_frames).expect("delay fits i64");
    let tolerance = u64::from(rate) / 500;

    let mut backbeat_ref = ControlDeck::new(rate, Percussion::Backbeat, 16);
    backbeat_ref.render(0);
    let mut kick_ref = ControlDeck::new(rate, Percussion::Kick, 16);
    kick_ref.render(0);
    let mut laid_back = ControlDeck::new(rate, Percussion::Backbeat, 16);
    laid_back.render(laid_back_frames);

    for reference in [&backbeat_ref, &kick_ref] {
        let report = reference.check(&laid_back);
        assert!(!report.complete, "{rate}: {report:?}");
        assert_eq!(report.windows[0].verdict, Verdict::Failed);
        assert_eq!(report.windows[0].sides[1].offsets.len(), 8);
        for &offset in &report.windows[0].sides[1].offsets {
            assert!(offset.abs_diff(laid_back_i64) <= tolerance);
        }
    }

    let mut sparse = ControlDeck::new(rate, Percussion::Kick, 16);
    sparse.attacks.truncate(3);
    sparse.render(0);
    let sparse_report = kick_ref.check(&sparse);
    assert!(!sparse_report.complete);
    assert_eq!(
        sparse_report.windows[0].verdict,
        Verdict::Indeterminate("insufficient annotated attacks")
    );
    assert_eq!(
        sparse_report.windows[0].frames,
        0..i64::try_from(kick_ref.pcm.len()).expect("window end fits i64")
    );

    let mut missing_consumed = ControlDeck::new(rate, Percussion::Kick, 16);
    missing_consumed.render(0);
    missing_consumed.attacks[0].consumed = None;
    let consumed_report = kick_ref.check(&missing_consumed);
    assert!(!consumed_report.complete);
    assert_eq!(
        consumed_report.windows[0].verdict,
        Verdict::Indeterminate("missing consumed source position")
    );

    let mut missing_context = ControlDeck::new(rate, Percussion::Kick, 32);
    missing_context.render(0);
    missing_context.beats.truncate(17);
    let context_report = missing_context.check(&missing_context);
    assert!(!context_report.complete);
    assert_eq!(context_report.windows.len(), 2);
    assert_eq!(context_report.windows[0].verdict, Verdict::Passed);
    assert_eq!(
        context_report.windows[1].verdict,
        Verdict::Indeterminate("missing PCM or four-bar context")
    );
    let half = i64::try_from(missing_context.pcm.len() / 2).expect("half length fits i64");
    assert_eq!(context_report.windows[1].frames, half..half * 2);

    let mut long_ref = ControlDeck::new(rate, Percussion::Backbeat, 48);
    long_ref.render(0);
    let mut local_drift = ControlDeck::new(rate, Percussion::Backbeat, 48);
    for attack in &mut local_drift.attacks[8..16] {
        attack.consumed = Some(attack.host + laid_back_i64);
    }
    local_drift.render(0);
    let drift_report = long_ref.check(&local_drift);
    assert_eq!(drift_report.windows.len(), 33);
    assert_eq!(drift_report.windows[0].verdict, Verdict::Passed);
    assert_eq!(drift_report.windows[16].verdict, Verdict::Failed);
    assert_eq!(drift_report.windows[32].verdict, Verdict::Passed);
    assert!(!drift_report.complete);
    let worst = drift_report.worst.expect("qualified windows report worst");
    assert_eq!(drift_report.windows[worst].verdict, Verdict::Failed);
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_marker_profile_remains_frame_exact(#[case] rate: u32) {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let quarter = rate_frames / 4;
    let period = rate_frames / 2;
    let beats = [
        quarter,
        quarter + period,
        quarter + period * 2,
        quarter + period * 3,
    ];
    let failures = |shift: usize| {
        let mut pcm = vec![0.0_f32; rate_frames * 2];
        for beat in beats {
            pcm[beat + shift] = 1.0;
        }
        host_beat_alignment_failures("exact-score", &pcm, 1, rate, &beats)
    };
    assert!(failures(0).is_empty());
    assert_eq!(failures(1).len(), beats.len());
}

fn require_adverse_rejection(profile: &str, case: &str, failures: &[String]) -> Result<(), String> {
    if failures.is_empty() {
        Err(format!(
            "{profile} accepted adverse control `{case}` with zero failures"
        ))
    } else {
        Ok(())
    }
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_estimated_profile_fails_adverse_rejection_contract(#[case] rate: u32) {
    let rate_frames = usize::try_from(rate).expect("sample rate fits usize");
    let delay = rate_frames / 50;
    let pulses = cochlea_pulses(rate, 127.0);

    let antiphase: Vec<f32> = pulses.iter().map(|&sample| -sample).collect();
    let antiphase_red = require_adverse_rejection(
        "estimated_synchronization_failures",
        "cross-deck-antiphase",
        &synchronization_failures(
            "estimated-antiphase",
            &[&pulses, &antiphase],
            1,
            rate,
            127.0,
        ),
    )
    .expect_err("estimated profile must fail the antiphase adverse-rejection contract");
    eprintln!("REAL_MUSIC_PHASE_ESTIMATED_RED[{rate}]: {antiphase_red}");

    let shifted_both = [vec![0.0_f32; delay], pulses].concat();
    let shifted_red = require_adverse_rejection(
        "estimated_synchronization_failures",
        "both-decks-shifted-20ms-vs-host",
        &synchronization_failures(
            "estimated-both-shifted-20ms",
            &[&shifted_both, &shifted_both],
            1,
            rate,
            127.0,
        ),
    )
    .expect_err("estimated profile must fail the Host-shift adverse-rejection contract");
    eprintln!("REAL_MUSIC_PHASE_ESTIMATED_RED[{rate}]: {shifted_red}");

    let hats = hat_pulse_train(rate);
    let hats_red = require_adverse_rejection(
        "fullband_marked_synchronization_failures",
        "16khz-hats-without-kick-or-snare",
        &marked_synchronization_failures("fullband-hats", &[&hats, &hats], 1, rate, 120.0),
    )
    .expect_err("full-band markers must fail the hats-without-percussion rejection contract");
    eprintln!("REAL_MUSIC_PHASE_ESTIMATED_RED[{rate}]: {hats_red}");

    let mut kick_ref = ControlDeck::new(rate, Percussion::Kick, 16);
    kick_ref.render(0);
    let mut kick_shifted = ControlDeck::new(rate, Percussion::Kick, 16);
    kick_shifted.render(delay);
    let shifted_report = kick_shifted.check(&kick_shifted);
    assert!(!shifted_report.complete);
    assert_eq!(shifted_report.windows[0].verdict, Verdict::Failed);

    let mut kick_antiphase = ControlDeck::new(rate, Percussion::Kick, 16);
    kick_antiphase.render(0);
    for frame in &mut kick_antiphase.pcm {
        *frame = [-frame[0], -frame[1]];
    }
    let antiphase_report = kick_ref.check(&kick_antiphase);
    assert!(!antiphase_report.complete);
    assert_eq!(
        antiphase_report.windows[0].verdict,
        Verdict::Indeterminate("opposite kick polarity across decks")
    );

    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut ref_deck = ControlDeck::new(rate, profile, 16);
        ref_deck.render(0);
        let mut hat_deck = ControlDeck::new(rate, profile, 16);
        hat_deck.hats();
        let report = ref_deck.check(&hat_deck);
        assert!(!report.complete);
        assert!(report.windows[0].sides[1].candidates.is_empty());
        assert!(matches!(
            report.windows[0].verdict,
            Verdict::Indeterminate(_)
        ));
    }
}
