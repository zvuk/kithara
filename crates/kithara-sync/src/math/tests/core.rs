pub(super) use std::num::{NonZeroU16, NonZeroU32};

pub(super) use kithara_platform::time::Duration as Position;
pub(super) use kithara_test_utils::kithara;

use super::{fixtures::source_grid, *};
pub(super) use crate::{Meter, Tempo, TempoStep, TrackBeat, TrackGrid};

#[kithara::test]
fn entry_family_uses_the_media_offset_and_the_requested_side() {
    let host = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::DEFAULT,
        },
        NonZeroU16::new(4).expect("meter"),
        NonZeroU32::new(48_000).expect("rate"),
    );
    let model = TrackGrid::new(
        (0..=8)
            .map(|ordinal| TrackBeat {
                at: ordinal.to_f64().expect("fixture beat ordinal fits f64"),
                ordinal,
            })
            .collect(),
        [0, 4, 8]
            .into_iter()
            .map(|beat_ordinal| TrackBeat {
                at: beat_ordinal
                    .to_f64()
                    .expect("fixture downbeat ordinal fits f64"),
                ordinal: beat_ordinal,
            })
            .collect(),
        Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("meter"),
            origin_beat_ordinal: 0,
        }),
        60.0,
        Some(8.0),
    )
    .expect("consistent grid");
    let grid = model;
    let position = Position::from_secs_f64(0.5);
    assert_eq!(
        speed(&host, &source_grid(&grid), position, SessionFrame::new(0))
            .expect("mapped source speed"),
        2.0
    );
    assert_eq!(
        entry(
            &host,
            &source_grid(&grid),
            position,
            Bound::AtOrAfter(SessionFrame::new(20_000))
        ),
        Some(SessionFrame::new(108_000))
    );
    assert_eq!(
        entry(
            &host,
            &source_grid(&grid),
            position,
            Bound::AtOrBefore(SessionFrame::new(20_000))
        ),
        Some(SessionFrame::new(12_000))
    );
    assert_eq!(
        entry(
            &host,
            &source_grid(&grid),
            position,
            Bound::AtOrAfter(SessionFrame::new(12_000))
        ),
        Some(SessionFrame::new(12_000))
    );
    assert_eq!(
        phase_error(
            &host,
            &source_grid(&grid),
            position,
            SessionFrame::new(12_000)
        )
        .expect("mapped source phase")
        .beats,
        0.0
    );
    assert_eq!(
        jump_target(
            &host,
            &source_grid(&grid),
            position,
            SessionFrame::new(9_600)
        )
        .expect("mapped nearest phase"),
        Position::from_secs_f64(0.4)
    );
    assert!(
        entry(
            &host,
            &source_grid(&grid),
            Position::from_secs(9),
            Bound::AtOrAfter(SessionFrame::new(0))
        )
        .is_none()
    );
    let mut beats = grid.beats().to_vec();
    for beat in &mut beats {
        beat.at = (beat.ordinal / 2).to_f64().expect("paired beat")
            + if beat.ordinal % 2 == 0 { 0.0 } else { 0.4 };
    }
    let nonuniform = TrackGrid::new(beats, Vec::new(), None, grid.bpm(), grid.duration())
        .expect("unequal observed intervals");
    let cue = Position::from_millis(600);
    assert_eq!(
        speed(
            &host,
            &source_grid(&nonuniform),
            cue,
            SessionFrame::new(14_400)
        )
        .expect("local speed"),
        1.2,
    );
    assert_eq!(
        jump_target(
            &host,
            &source_grid(&nonuniform),
            cue,
            SessionFrame::new(14_400)
        )
        .expect("nearest source-grid phase"),
        Position::from_millis(760),
    );
    let unbounded = TrackGrid::new(
        nonuniform.beats().to_vec(),
        nonuniform.downbeats().to_vec(),
        nonuniform.meter(),
        nonuniform.bpm(),
        None,
    )
    .expect("observed grid without a stated end");
    assert!(source_grid(&unbounded).maximum_slope().is_some());
}

#[kithara::test]
#[case::one_beat(4, Some((1, 0)), 1.0)]
#[case::two_beats(4, Some((2, 1)), 2.0)]
#[case::four_beats(4, Some((4, 0)), 4.0)]
#[case::eight_beats(4, Some((8, 1)), 4.0)]
#[case::three_against_four(4, Some((3, -1)), 1.0)]
#[case::four_against_six(6, Some((4, 0)), 2.0)]
#[case::unmetered(4, None, 1.0)]
fn seeks_match_the_shared_meter_period_at_every_host_phase(
    #[case] host_meter: u16,
    #[case] source_meter: Option<(u16, i64)>,
    #[case] expected_period: f64,
) {
    let host = fixtures::host(120.0, host_meter);
    let model = fixtures::grid(1_536_000, 1_536_000, 24_000, 0, source_meter);
    let grid = source_grid(&model);
    let requested = Position::from_millis(10_200);
    for quarter in 0..u32::from(host_meter) * 4 {
        let at = SessionFrame::new(i64::from(quarter) * 6_000);
        let target =
            jump_target(&host, &grid, requested, at).expect("a covered target at every host phase");
        let error = phase_error(&host, &grid, target, at).expect("mapped target phase");
        assert_eq!(error.period, expected_period);
        assert!(error.beats.min(error.period - error.beats) < 1e-8);
        assert!(target.abs_diff(requested).as_secs_f64() <= expected_period * 0.25);
        assert_eq!(entry(&host, &grid, target, Bound::AtOrAfter(at)), Some(at));
    }
}

#[kithara::test]
fn correction_bounds_every_step_and_cancels_the_phase_integral() {
    let epsilon = 0.001_f32;
    let model = TrackGrid::new(
        [(0, 0.0), (400_000, 200_000.0)]
            .into_iter()
            .map(|(ordinal, at)| TrackBeat { at, ordinal })
            .collect(),
        Vec::new(),
        None,
        120.0,
        Some(200_000.0),
    )
    .expect("long affine source region");
    for (from, to, seconds) in [
        (1.0, 1.0, 0.01_f64),
        (1.0, 1.1, -0.01),
        (1.2, 1.0, 0.02),
        (1.0, 1.0, 0.0),
        (1.0, 1.0, 1.01),
    ] {
        let plan = checked_correction(from, to, epsilon).expect("bounded slew");
        let mut previous = from;
        for step in &plan.steps {
            assert!((step.speed - previous).abs() <= f64::from(epsilon));
            assert!(step.seconds >= 0.0 && step.seconds.is_finite());
            previous = step.speed;
        }
        assert_eq!(previous, to);
        let host = fixtures::host(120.0 * to, 4);
        let cue = Position::from_secs_f64(1.0 + seconds.rem_euclid(0.5));
        let error = phase_error(&host, &source_grid(&model), cue, SessionFrame::new(0))
            .expect("source phase");
        let Some(Slew::Corrects {
            curve, frames: end, ..
        }) = slew(
            &host,
            &source_grid(&model),
            cue,
            SessionFrame::new(0),
            epsilon,
            SlewCause::Drift { from },
            u64::MAX,
        )
        else {
            panic!("source-aware correction");
        };
        let actual = cue.as_secs_f64() + future_law::advance(&curve, 0, end) / 48_000.0;
        let geometry = source_grid(&model);
        let expected = geometry
            .media_at(
                geometry
                    .beat_at(cue.as_secs_f64())
                    .expect("initial source beat")
                    - error.wrapped(1.0)
                    + 2.0 * to * end.to_f64().expect("deadline") / 48_000.0,
            )
            .expect("phase closure inside source geometry");
        assert!((actual - expected).abs() < 1e-8);
    }

    assert_eq!(
        slew(
            &fixtures::host(120.0 * 5.0, 4),
            &source_grid(&model),
            Position::from_secs_f64(1.0),
            SessionFrame::new(0),
            epsilon,
            SlewCause::Drift { from: 1.0 },
            u64::MAX,
        ),
        None,
        "a drift toward a speed past the playable range has no plan"
    );
}
