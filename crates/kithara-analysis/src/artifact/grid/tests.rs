use std::num::{NonZeroU16, NonZeroU32};

use kithara_beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION};
use kithara_platform::time::Duration;
use kithara_sync::Meter;
use kithara_test_utils::kithara;
use num_traits::cast::ToPrimitive;
use rangemap::RangeSet;

use super::BeatGridUnavailable;
use crate::{
    BeatArtifact,
    artifact::{
        FitRegion,
        snapshot::{BeatSnapshot, BeatState},
        track::{AnalysisToken, TrackAnalysis},
    },
    consts,
};

fn analysis(
    rate: u32,
    beats: &[u64],
    downbeats: &[u64],
    extent: Option<u64>,
    state: BeatState,
) -> TrackAnalysis {
    artifact_analysis(
        rate,
        BeatArtifact::new(
            consts::BPM,
            beats.iter().map(|frame| (*frame, Some(1.0))).collect(),
            downbeats.iter().map(|frame| (*frame, Some(0.9))).collect(),
        ),
        extent,
        state,
    )
}

fn artifact_analysis(
    rate: u32,
    artifact: BeatArtifact,
    extent: Option<u64>,
    state: BeatState,
) -> TrackAnalysis {
    artifact_analysis_at(rate, artifact, extent, state, Some(Duration::ZERO))
}

fn artifact_analysis_at(
    rate: u32,
    artifact: BeatArtifact,
    extent: Option<u64>,
    state: BeatState,
    origin: Option<Duration>,
) -> TrackAnalysis {
    let mut coverage = RangeSet::new();
    let covered_end = extent.or_else(|| {
        artifact
            .beats()
            .last()
            .and_then(|&frame| frame.checked_add(1))
    });
    if let Some(end) = covered_end.filter(|&end| end > 0) {
        coverage.insert(0..end);
    }
    TrackAnalysis::builder()
        .maybe_media_origin(origin)
        .token(AnalysisToken::from("track-42"))
        .source_sample_rate(NonZeroU32::new(rate).expect("invariant: a fixture rate is set"))
        .coverage(coverage)
        .beat(BeatSnapshot::new(artifact, state, Vec::new()))
        .maybe_extent(extent)
        .revision(7)
        .build()
}

fn grid(analysis: &TrackAnalysis) -> BeatGridModel {
    BeatGridModel::try_from(analysis).expect("the pass states a grid")
}

fn times(model: &BeatGridModel) -> Vec<(i64, f64)> {
    model
        .as_raw()
        .beats
        .iter()
        .map(|beat| (beat.ordinal, beat.at))
        .collect()
}

/// Detected frames become media seconds here and nowhere else.
#[kithara::test(native)]
fn a_pass_publishes_its_beats_as_media_seconds_on_its_own_grid() {
    let beats: Vec<u64> = (0..4).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        Some(4 * consts::PERIOD_48),
        BeatState::Provisional,
    ));

    assert_eq!(
        model.as_raw().model_id,
        "track-42",
        "the token names the model"
    );
    assert_eq!(model.as_raw().revision, 7);
    assert_eq!(model.as_raw().state, BeatGridState::Provisional);
    assert_eq!(model.as_raw().bpm, consts::BPM);
    assert_eq!(
        model.as_raw().duration,
        Some(2.0),
        "the extent states the length"
    );
    assert_eq!(times(&model), [(0, 0.0), (1, 0.5), (2, 1.0), (3, 1.5)]);
}

fn tempos(model: &BeatGridModel) -> Vec<f64> {
    model
        .as_raw()
        .beats
        .windows(2)
        .map(|pair| 60.0 / (pair[1].at - pair[0].at))
        .collect()
}

/// A detector reads beats on its own frame clock, so a steady track
/// arrives with gaps a whole detector frame apart; the tempo is the
/// track's, and the rounding is not.
#[kithara::test(native)]
fn beats_rounded_to_the_detector_clock_state_the_steady_tempo() {
    const DETECTOR_FPS: f64 = 50.0;
    const TEMPO: f64 = 120.02;
    let beats: Vec<u64> = (0..=100)
        .map(|beat| {
            let at = 0.013 + f64::from(beat) * 60.0 / TEMPO;
            let rounded = (at * DETECTOR_FPS).round() / DETECTOR_FPS;
            (rounded * f64::from(consts::RATE_48))
                .round()
                .to_u64()
                .expect("a beat before the media end is a frame")
        })
        .collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        beats.last().copied(),
        BeatState::Final,
    ));

    for tempo in tempos(&model) {
        assert!((tempo - TEMPO).abs() < 0.1, "a beat states {tempo} BPM");
    }
}

/// A tempo the music really changes is not rounding: each side keeps its own.
#[kithara::test(native)]
#[case::sixteen(16u64)]
#[case::sixty_four(64u64)]
fn a_real_tempo_change_keeps_both_tempos(#[case] count: u64) {
    let slow = consts::PERIOD_48;
    let fast = consts::PERIOD_48 * 20 / 21;
    let beats: Vec<u64> = (0..count)
        .map(|beat| beat * slow)
        .chain((0..count).map(|beat| count * slow + beat * fast))
        .collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));

    let tempos = tempos(&model);
    assert!((tempos[0] - 120.0).abs() < 0.1, "opens at {}", tempos[0]);
    let end = tempos[tempos.len() - 1];
    assert!((end - 126.0).abs() < 0.1, "ends at {end}");
}

/// The model carries no sample rate, so two passes over the same music
/// must agree once their frames are read against their own rates.
#[kithara::test(native)]
fn the_same_music_states_the_same_grid_from_either_source_rate() {
    let at_48: Vec<u64> = (0..4).map(|beat| beat * consts::PERIOD_48).collect();
    let at_44_1: Vec<u64> = (0..4).map(|beat| beat * consts::PERIOD_44_1).collect();

    assert_eq!(
        times(&grid(&analysis(
            consts::RATE_48,
            &at_48,
            &[],
            None,
            BeatState::Final
        ))),
        times(&grid(&analysis(
            consts::RATE_44_1,
            &at_44_1,
            &[],
            None,
            BeatState::Final
        )))
    );
}

/// The gap between two analysed islands costs the grid no beats.
#[kithara::test(native)]
fn islands_keep_the_ordinals_the_music_gives_them() {
    let beats = [
        0,
        consts::PERIOD_48,
        60 * consts::PERIOD_48,
        61 * consts::PERIOD_48,
    ];
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Provisional,
    ));

    assert_eq!(
        model
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        [0, 1, 60, 61],
        "the ordinal counts beats of the music, never entries of the list"
    );
}

/// A track a hair slower than its stated tempo drifts a whole beat off
/// the stated period within a few minutes; every beat it keeps is still
/// one beat after the one before it.
#[kithara::test(native)]
fn a_tempo_drifting_from_the_stated_one_keeps_every_beat() {
    let slow = consts::PERIOD_48 + consts::PERIOD_48 / 100;
    let beats: Vec<u64> = (0..100).map(|beat| beat * slow).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));

    assert_eq!(
        model
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        (0..100).collect::<Vec<_>>()
    );
}

#[kithara::test(native)]
#[case::stray_marker(1)]
#[case::offbeat_intro(2)]
#[case::wrong_detector_tempo(3)]
#[case::scattered_phrase(4)]
#[case::stated_tempo(5)]
fn a_steady_grid_fits_the_music_before_numbering_it(#[case] scenario: u8) {
    let period = consts::PERIOD_48;
    let beats: Vec<u64> = (0..256u64)
        .map(|beat| {
            let shift = match scenario {
                1 if beat == 100 => period / 5,
                2 if beat < 50 => period / 2,
                4 if (100..124).contains(&beat) => period * (beat % 7 + 1) / 10,
                _ => 0,
            };
            beat * period + shift
        })
        .collect();
    let reported = if scenario >= 2 { 121.2 } else { 120.0 };
    let model = grid(&artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(
            reported,
            beats.iter().map(|frame| (*frame, Some(1.0))).collect(),
            Vec::new(),
        ),
        None,
        BeatState::Final,
    ));
    let kept = &model.as_raw().beats;
    assert!(
        kept.len() >= if scenario == 2 { 206 } else { 220 },
        "the music survives the noisy phrase"
    );
    let first = kept.first().expect("steady beats survive");
    if scenario == 2 {
        assert!(
            (first.at - 25.0).abs() < 0.005,
            "the intro's offbeats are omitted"
        );
    }
    for beat in kept {
        let expected = first.at + (beat.ordinal - first.ordinal).to_f64().expect("ordinal") * 0.5;
        assert!(
            (beat.at - expected).abs() < 0.005,
            "beat {beat:?} left the tempo line"
        );
    }
    for pair in kept.windows(2) {
        let local = 60.0
            * (pair[1].ordinal - pair[0].ordinal)
                .to_f64()
                .expect("ordinal")
            / (pair[1].at - pair[0].at);
        assert!((local / 120.0 - 1.0).abs() < 1e-3, "local tempo {local}");
    }
    assert!(
        (model.as_raw().bpm - 120.0).abs() < 0.01,
        "stated tempo follows the line"
    );
}

fn ordinals(model: &BeatGridModel) -> Vec<i64> {
    model
        .as_raw()
        .beats
        .iter()
        .map(|beat| beat.ordinal)
        .collect()
}

fn half_beats(half_beats: impl Iterator<Item = u64>) -> Vec<u64> {
    half_beats
        .map(|half| half * consts::PERIOD_48 / 2)
        .collect()
}

/// A tracker that slips half a beat onto the off-beats for a phrase and
/// back names no whole beat there; the music on either side is still one
/// run of whole beats, counted across the slip.
#[kithara::test(native)]
fn a_phrase_tracked_half_a_beat_off_leaves_the_beats_around_it_counted() {
    let beats = half_beats(
        (0..20)
            .map(|beat| 2 * beat)
            .chain((20..25).map(|beat| 2 * beat + 1))
            .chain((26..46).map(|beat| 2 * beat)),
    );
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));

    assert_eq!(ordinals(&model), (0..20).chain(26..46).collect::<Vec<_>>());
}

/// A stray first marker half a beat before the music names no beat of
/// it, and does not cost the music its beats.
#[kithara::test(native)]
fn a_stray_first_marker_does_not_cost_the_music_its_beats() {
    let beats = half_beats(std::iter::once(0).chain((1..20).map(|beat| 2 * beat + 1)));
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));

    assert_eq!(ordinals(&model), (0..19).collect::<Vec<_>>());
    assert_eq!(
        model.as_raw().beats.first().map(|beat| beat.at),
        Some(0.75),
        "the grid opens on the music, not on the stray marker"
    );
}

/// A pass that does not yet know the length still states what it heard.
#[kithara::test(native)]
fn an_unknown_length_does_not_withhold_the_grid() {
    let model = grid(&analysis(
        consts::RATE_48,
        &[0, consts::PERIOD_48],
        &[],
        None,
        BeatState::Provisional,
    ));

    assert_eq!(model.as_raw().duration, None);
    assert_eq!(model.as_raw().beats.len(), 2);
}

#[kithara::test(native)]
fn a_later_pass_publishes_the_same_grid_as_final() {
    let beats = [0, consts::PERIOD_48];
    let provisional = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        Some(2 * consts::PERIOD_48),
        BeatState::Provisional,
    ));
    let final_pass = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        Some(2 * consts::PERIOD_48),
        BeatState::Final,
    ));

    assert_eq!(final_pass.as_raw().state, BeatGridState::Final);
    assert_eq!(
        times(&final_pass),
        times(&provisional),
        "settling changes the claim, not the beats"
    );
    assert_eq!(final_pass.as_raw().model_id, provisional.as_raw().model_id);
}

/// An artifact built entirely by extrapolation reports no tempo, and a
/// typed refusal is what a caller gets - the waveform is untouched.
#[kithara::test(native)]
fn a_degraded_artifact_states_no_grid() {
    let degraded = artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(0.0, vec![(0, None), (100, None)], Vec::new()),
        Some(consts::PERIOD_48),
        BeatState::Final,
    );

    assert_eq!(
        BeatGridModel::try_from(&degraded),
        Err(BeatGridUnavailable::Tempo { bpm: 0.0 })
    );
}

#[kithara::test(native)]
fn a_pass_without_a_beat_artifact_states_no_grid() {
    let waveform_only = TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(AnalysisToken::from("track-42"))
        .source_sample_rate(
            NonZeroU32::new(consts::RATE_48).expect("invariant: a fixture rate is set"),
        )
        .revision(0)
        .build();

    assert_eq!(
        BeatGridModel::try_from(&waveform_only),
        Err(BeatGridUnavailable::NoBeats)
    );
}

/// A marker too far from a whole beat names none, so the grid leaves it
/// out rather than guessing an ordinal for it; the markers that do name a
/// beat follow the fitted line, with a gap where nothing was proved.
#[kithara::test(native)]
fn a_marker_that_names_no_beat_is_left_out_of_the_grid() {
    let model = grid(&analysis(
        consts::RATE_48,
        &[0, consts::PERIOD_48, 40_000, 3 * consts::PERIOD_48],
        &[],
        None,
        BeatState::Provisional,
    ));

    assert_eq!(model.as_raw().bpm, consts::BPM);
    assert_eq!(
        model
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        [0, 1, 3],
        "a guessed ordinal is not an observation, and its neighbours keep theirs"
    );
}

#[kithara::test(native)]
fn the_bar_the_downbeats_keep_becomes_the_meter() {
    let beats: Vec<u64> = (0..16).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[
            0,
            4 * consts::PERIOD_48,
            8 * consts::PERIOD_48,
            12 * consts::PERIOD_48,
        ],
        None,
        BeatState::Final,
    ));

    assert_eq!(downbeat_ordinals(&model), [0, 4, 8, 12]);
    assert_eq!(
        model
            .as_raw()
            .meter
            .map(|meter| (meter.beats_per_bar.get(), meter.origin_beat_ordinal)),
        Some((4, 0))
    );
}

/// A bar line off every beat casts no vote, and the one left measures no
/// bar: the pass states no bars rather than a phase nothing repeats.
#[kithara::test(native)]
fn one_placed_bar_line_measures_no_bar() {
    let beats: Vec<u64> = (0..5).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[0, 30_000],
        None,
        BeatState::Provisional,
    ));

    assert!(model.geometry().downbeats().is_empty());
    assert_eq!(model.as_raw().meter, None);
    assert_eq!(
        model.as_raw().beats.len(),
        5,
        "the beats themselves still stand"
    );
}

fn downbeat_ordinals(model: &BeatGridModel) -> Vec<i64> {
    model
        .geometry()
        .downbeats()
        .iter()
        .map(|downbeat| downbeat.ordinal)
        .collect()
}

/// A detector hears a bar line on the wrong beat now and then; the bars
/// around it outvote it instead of withdrawing the whole grid.
#[kithara::test(native)]
fn a_bar_line_on_the_wrong_beat_is_outvoted() {
    let beats: Vec<u64> = (0..21).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[0, 4, 8, 10, 12, 16, 20].map(|beat| beat * consts::PERIOD_48),
        None,
        BeatState::Final,
    ));

    assert_eq!(downbeat_ordinals(&model), [0, 4, 8, 12, 16, 20]);
    assert_eq!(
        model
            .as_raw()
            .meter
            .map(|meter| (meter.beats_per_bar.get(), meter.origin_beat_ordinal)),
        Some((4, 4))
    );
}

/// A missing bar start leaves the bar phase unconfirmed.
/// Confirmation needs four consecutive supported bars.
#[kithara::test(native)]
fn a_skipped_bar_start_leaves_the_phase_unconfirmed() {
    let beats: Vec<u64> = (0..17).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[0, 4, 12, 16].map(|beat| beat * consts::PERIOD_48),
        None,
        BeatState::Final,
    ));

    assert!(downbeat_ordinals(&model).is_empty());
    assert_eq!(model.as_raw().meter, None);
    assert_eq!(model.as_raw().beats.len(), 17);
}

/// Bar lines split evenly between two phases prove neither.
#[kithara::test(native)]
fn bar_lines_split_between_two_phases_state_no_bar() {
    let beats: Vec<u64> = (0..15).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[0, 4, 10, 14].map(|beat| beat * consts::PERIOD_48),
        None,
        BeatState::Final,
    ));

    assert!(model.geometry().downbeats().is_empty());
    assert_eq!(model.as_raw().meter, None);
}

/// Extrapolation stops where the media does.
#[kithara::test(native)]
fn a_marker_past_the_stated_length_is_dropped_rather_than_published() {
    let beats: Vec<u64> = (0..4).map(|beat| beat * consts::PERIOD_48).collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        Some(2 * consts::PERIOD_48),
        BeatState::Final,
    ));

    assert_eq!(times(&model), [(0, 0.0), (1, 0.5), (2, 1.0)]);
}

#[kithara::test]
fn a_raw_grid_with_an_origin_matches_the_imported_media_grid() {
    let imported = BeatGridModel::try_from(RawBeatGrid {
        duration: Some(8.0),
        bpm: 120.0,
        beats: (0..16)
            .map(|ordinal| GridBeat {
                at: f64::from(ordinal) * 0.5,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("four beats form a bar"),
            origin_beat_ordinal: 0,
        }),
        schema_version: SCHEMA_VERSION,
        model_id: "track-42".to_owned(),
        revision: 7,
        state: BeatGridState::Final,
    })
    .expect("the authored media grid is valid");
    let rate = NonZeroU32::new(44_100).expect("test rate is non-zero");
    let spec = kithara_signal::AudioSpec::mono(rate);
    for offset in [529, 1105] {
        let raw = BeatArtifact::new(
            120.0,
            (0..16)
                .map(|beat| (offset + beat * 22_050, Some(1.0)))
                .collect(),
            [0, 4, 8, 12]
                .map(|beat| (offset + beat * 22_050, Some(0.9)))
                .to_vec(),
        );
        let analysis = artifact_analysis_at(
            rate.get(),
            raw.clone(),
            Some(offset + 352_800),
            BeatState::Final,
            Some(spec.duration_for(offset).expect("origin is representable")),
        );
        assert_eq!(grid(&analysis), imported, "raw origin {offset}");
        assert_eq!(
            analysis.beat().expect("raw artifact survives").artifact(),
            &raw
        );
        assert_eq!(analysis.extent(), Some(offset + 352_800));
    }
}

#[kithara::test]
fn a_positive_first_native_position_is_not_rebased_as_media_zero() {
    let raw = BeatArtifact::new(
        120.0,
        [12_000, 36_000, 60_000]
            .map(|frame| (frame, Some(1.0)))
            .to_vec(),
        Vec::new(),
    );
    let analysis = artifact_analysis_at(
        48_000,
        raw,
        Some(96_000),
        BeatState::Final,
        Some(Duration::ZERO),
    );
    assert_eq!(times(&grid(&analysis)), [(0, 0.25), (1, 0.75), (2, 1.25)]);
    assert_eq!(grid(&analysis).as_raw().duration, Some(2.0));
}

#[kithara::test]
fn an_unknown_media_origin_refuses_a_grid_and_retains_raw_artifacts() {
    let raw = BeatArtifact::new(
        120.0,
        vec![(529, Some(1.0)), (22_579, Some(1.0))],
        Vec::new(),
    );
    let analysis = artifact_analysis_at(44_100, raw.clone(), Some(44_629), BeatState::Final, None);
    assert_eq!(
        BeatGridModel::try_from(&analysis),
        Err(BeatGridUnavailable::MediaOrigin)
    );
    assert_eq!(analysis.media_origin(), None);
    assert_eq!(analysis.extent(), Some(44_629));
    assert_eq!(
        analysis
            .beat()
            .expect("raw artifact remains available")
            .artifact(),
        &raw
    );
}

#[kithara::test]
fn only_the_public_projection_omits_markers_before_media_zero() {
    let raw = BeatArtifact::new(
        120.0,
        [0, 24_000, 48_000, 72_000]
            .map(|frame| (frame, Some(1.0)))
            .to_vec(),
        vec![(0, Some(0.9))],
    );
    let analysis = artifact_analysis_at(
        48_000,
        raw.clone(),
        Some(96_000),
        BeatState::Final,
        Some(Duration::from_millis(500)),
    );
    let public = grid(&analysis);
    assert_eq!(times(&public), [(0, 0.0), (1, 0.5), (2, 1.0)]);
    assert_eq!(public.as_raw().duration, Some(1.5));
    assert!(public.geometry().downbeats().is_empty());
    assert_eq!(
        analysis.beat().expect("raw artifact survives").artifact(),
        &raw
    );
}

#[kithara::test]
fn an_extent_before_the_media_origin_is_a_typed_refusal() {
    let analysis = artifact_analysis_at(
        48_000,
        BeatArtifact::new(120.0, vec![(24_000, Some(1.0))], Vec::new()),
        Some(12_000),
        BeatState::Final,
        Some(Duration::from_millis(500)),
    );
    assert_eq!(
        BeatGridModel::try_from(&analysis),
        Err(BeatGridUnavailable::MediaExtent {
            origin: 24_000,
            end: 12_000,
        })
    );
}

fn meter_pair(model: &BeatGridModel) -> Option<(u16, i64)> {
    model
        .as_raw()
        .meter
        .map(|m| (m.beats_per_bar.get(), m.origin_beat_ordinal))
}

fn steady_frames(range: std::ops::Range<u64>) -> Vec<u64> {
    range.map(|beat| beat * consts::PERIOD_48).collect()
}

fn measured_frames(range: std::ops::Range<u64>) -> Vec<(u64, Option<f32>)> {
    range
        .map(|beat| (beat * consts::PERIOD_48, Some(0.9)))
        .collect()
}

fn grid48(beats: &[u64], downbeats: &[u64], extent: Option<u64>) -> BeatGridModel {
    grid(&analysis(
        consts::RATE_48,
        beats,
        downbeats,
        extent,
        BeatState::Final,
    ))
}

#[kithara::test(native)]
fn extrapolated_markers_in_artifact_do_not_influence_fit_or_meter() {
    let beats: Vec<(u64, Option<f32>)> = measured_frames(0..32)
        .into_iter()
        .chain((32..64u64).map(|b| (b * consts::PERIOD_48 + 1_440, None)))
        .collect();
    let downbeats: Vec<(u64, Option<f32>)> = measured_frames(0..32)
        .into_iter()
        .step_by(4)
        .chain(
            (33..64u64)
                .step_by(4)
                .map(|b| (b * consts::PERIOD_48 + 1_440, None)),
        )
        .collect();
    let model = grid(&artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(consts::BPM, beats, downbeats),
        None,
        BeatState::Final,
    ));

    assert_eq!(ordinals(&model), (0..32).collect::<Vec<_>>());
    assert!((model.as_raw().bpm - consts::BPM).abs() < 0.01);
    assert_eq!(meter_pair(&model), Some((4, 8)));
}

#[kithara::test(native)]
fn drifted_fade_tail_extrapolates_from_steady_line() {
    let beats: Vec<(u64, Option<f32>)> = measured_frames(0..64)
        .into_iter()
        .chain((64..67u64).map(|b| (b * consts::PERIOD_48 - 13_440, Some(0.6))))
        .collect();
    let downbeats: Vec<(u64, Option<f32>)> =
        measured_frames(0..64).into_iter().step_by(4).collect();
    let extent = 43 * u64::from(consts::RATE_48);
    let analysis = artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(consts::BPM, beats, downbeats),
        Some(extent),
        BeatState::Final,
    );
    let model = grid(&analysis);
    let raw_beats = &model.as_raw().beats;
    let last = raw_beats.last().expect("outro extrapolated beats exist");
    assert!(
        last.at >= 42.0 && last.at < 43.0,
        "outro must reach fade tail on steady line, got {last:?}"
    );
    assert_eq!(last.ordinal, 85);
    assert_eq!(raw_beats.len(), 86);
    assert!((raw_beats[64].at - 32.0).abs() < 1e-6);

    let support = analysis.grid_support();
    assert_eq!(support.inlier_beats(), Some(64));
    assert_eq!(
        support.clean_spans(),
        std::slice::from_ref(&(0..63 * consts::PERIOD_48 + 1))
    );
}

#[kithara::test(native)]
fn vocal_intro_projects_bounded_up_to_horizon_and_stops_at_media_origin() {
    let long = artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(
            consts::BPM,
            measured_frames(40..80),
            measured_frames(40..80).into_iter().step_by(4).collect(),
        ),
        Some(80 * consts::PERIOD_48),
        BeatState::Final,
    );
    let long_model = grid(&long);
    assert_eq!(long_model.as_raw().beats.len(), 72);
    assert_eq!(long_model.as_raw().beats[0].ordinal, -32);
    assert!((long_model.as_raw().beats[0].at - 4.0).abs() < 1e-6);
    assert_eq!(long.grid_support().inlier_beats(), Some(40));
    assert_eq!(
        long.grid_support().clean_spans(),
        std::slice::from_ref(&(40 * consts::PERIOD_48..79 * consts::PERIOD_48 + 1))
    );

    let beats_short_intro = steady_frames(12..52);
    let short_model = grid48(&beats_short_intro, &[], Some(52 * consts::PERIOD_48));
    assert_eq!(short_model.as_raw().beats[0].ordinal, -12);
    assert!((short_model.as_raw().beats[0].at - 0.0).abs() < 1e-6);
    assert_eq!(short_model.as_raw().beats.len(), 52);
}

#[kithara::test(native)]
fn short_steady_run_does_not_extrapolate() {
    let model = grid48(
        &steady_frames(0..4),
        &[],
        Some(10 * u64::from(consts::RATE_48)),
    );
    assert_eq!(model.as_raw().beats.len(), 4);
}

#[kithara::test(native)]
fn unresolved_internal_gap_is_not_filled_by_extrapolation() {
    let beats: Vec<u64> = steady_frames(0..32)
        .into_iter()
        .chain(steady_frames(40..72))
        .collect();
    let model = grid48(&beats, &[], Some(72 * consts::PERIOD_48));
    assert_eq!(model.as_raw().beats.len(), 64);
    assert_eq!(ordinals(&model), (0..32).chain(40..72).collect::<Vec<_>>());
}

#[kithara::test(native)]
fn extrapolation_stops_at_unanalysed_coverage_and_tempo_split() {
    let measured = measured_frames(40..80);
    let extent = 80 * consts::PERIOD_48;
    let rate = u64::from(consts::RATE_48);
    let full_cov: RangeSet<u64> = std::iter::once(0..extent).collect();

    for (label, min_at, max_len, cov, unanalysed, regions) in [
        (
            "unanalysed hole",
            17.0,
            46_usize,
            full_cov.clone(),
            std::iter::once(15 * rate..17 * rate).collect(),
            Vec::new(),
        ),
        (
            "covered range",
            18.0,
            44,
            std::iter::once(18 * rate..extent).collect(),
            Vec::new(),
            Vec::new(),
        ),
        (
            "FitRegion split",
            18.0,
            44,
            full_cov,
            Vec::new(),
            vec![
                FitRegion::new(0, 18 * rate, 0.9),
                FitRegion::new(18 * rate, extent, 1.0),
            ],
        ),
    ] {
        let m = grid(&gap_test_analysis(
            measured.clone(),
            cov,
            unanalysed,
            regions,
            extent,
        ));
        assert!(
            m.as_raw()
                .beats
                .first()
                .is_some_and(|b| b.at >= min_at - 1e-9),
            "intro crossed {label}: {:?}",
            m.as_raw().beats.first()
        );
        assert!(
            m.as_raw().beats.len() > 40 && m.as_raw().beats.len() <= max_len,
            "{label}: unexpected len {}",
            m.as_raw().beats.len()
        );
        if max_len == 44 {
            assert_eq!(m.as_raw().beats.len(), 44, "{label}");
        }
    }
}

#[kithara::test(native)]
fn unknown_extent_publishes_measured_geometry_only() {
    let model = grid48(&steady_frames(16..80), &[], None);
    assert_eq!(model.as_raw().beats.len(), 64);
    assert!((model.as_raw().beats[0].at - 8.0).abs() < 1e-6);
}

#[kithara::test(native)]
fn central_four_bar_anchor_prefers_clean_central_bars_over_shifted_intro() {
    let downbeats = [1, 5, 24, 28, 32, 36, 40].map(|b| b * consts::PERIOD_48);
    assert_eq!(
        meter_pair(&grid48(&steady_frames(0..64), &downbeats, None)),
        Some((4, 24))
    );
}

#[kithara::test(native)]
fn central_four_bar_anchor_returns_none_on_equidistant_phase_conflict() {
    let downbeats = [5, 9, 13, 17, 43, 47, 51, 55].map(|b| b * consts::PERIOD_48);
    assert_eq!(
        grid48(&steady_frames(0..64), &downbeats, None)
            .as_raw()
            .meter,
        None
    );
}

#[kithara::test(native)]
fn central_four_bar_anchor_rejects_short_nine_beat_track() {
    let downbeats = [0, 4, 8].map(|b| b * consts::PERIOD_48);
    let model = grid48(&steady_frames(0..9), &downbeats, None);
    assert_eq!(model.as_raw().beats.len(), 9);
    assert_eq!(model.as_raw().meter, None);
}

#[kithara::test(native)]
fn non_four_meters_two_three_five_preserve_general_voted_bar() {
    let beats = steady_frames(0..24);
    for bar in [2u64, 3, 5] {
        let downbeats = (1..24)
            .step_by(usize::try_from(bar).expect("bar fits usize"))
            .map(|b| b * consts::PERIOD_48)
            .collect::<Vec<_>>();
        let model = grid48(&beats, &downbeats, None);
        assert_eq!(
            meter_pair(&model),
            Some((u16::try_from(bar).expect("bar fits u16"), 1)),
            "{bar}/4"
        );
    }
}

fn drifted_outro_analysis(drifted_end: u64) -> TrackAnalysis {
    let beats: Vec<(u64, Option<f32>)> = measured_frames(0..48)
        .into_iter()
        .chain((48..drifted_end).map(|b| (b * consts::PERIOD_48 - 4_800, Some(0.6))))
        .collect();
    let downbeats: Vec<(u64, Option<f32>)> =
        measured_frames(0..48).into_iter().step_by(4).collect();
    artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(consts::BPM, beats, downbeats),
        Some(100 * consts::PERIOD_48),
        BeatState::Final,
    )
}

#[kithara::test(native)]
fn soft_fading_edge_within_one_bar_still_extrapolates_with_reduced_horizon() {
    let analysis = drifted_outro_analysis(52);
    let model = grid(&analysis);
    let raw_beats = &model.as_raw().beats;
    let last = raw_beats.last().expect("outro extrapolated beats exist");
    assert!(
        last.ordinal > 51,
        "expected outro extrapolation, got {last:?}"
    );

    let evidence = analysis
        .beat()
        .and_then(|beat| beat.evidence())
        .expect("extrapolation evidence attached");
    assert_eq!(evidence.extrapolated().len(), 1);
    let range = &evidence.extrapolated()[0];
    assert_eq!(range, &(52..80));
    assert_eq!(last.ordinal + 1, range.end);

    let support = analysis.grid_support();
    assert_eq!(support.inlier_beats(), Some(48));
    assert_eq!(
        support.clean_spans(),
        std::slice::from_ref(&(0..47 * consts::PERIOD_48 + 1))
    );
}

#[kithara::test(native)]
fn drifted_edge_exceeding_one_bar_does_not_extrapolate() {
    let analysis = drifted_outro_analysis(54);
    let model = grid(&analysis);
    assert_eq!(model.as_raw().beats.len(), 54);
    assert_eq!(
        model.as_raw().beats.last().map(|beat| beat.ordinal),
        Some(53)
    );
    assert!(
        analysis
            .beat()
            .and_then(BeatSnapshot::evidence)
            .is_some_and(states_only_anchor)
    );
}

/// The publication states no provenance beyond the anchor of its lattice.
fn states_only_anchor(evidence: &crate::artifact::BeatEvidence) -> bool {
    evidence.extrapolated().is_empty() && evidence.period_witness().is_none()
}

#[kithara::test(native)]
fn ambiguous_bar_spacing_tie_does_not_promote_to_four_four() {
    let downbeats = [0, 4, 8, 11, 14].map(|b| b * consts::PERIOD_48);
    let model = grid48(
        &steady_frames(0..16),
        &downbeats,
        Some(16 * consts::PERIOD_48),
    );
    assert_eq!(model.as_raw().meter, None);
}

type GapBoundaryCase = (
    &'static str,
    RangeSet<u64>,
    Vec<std::ops::Range<u64>>,
    Vec<FitRegion>,
);

fn gap_boundary_cases(gap_start: u64, gap_end: u64, extent: u64) -> [GapBoundaryCase; 3] {
    let mut full_coverage = RangeSet::new();
    full_coverage.insert(0..extent);

    let mut uncovered = RangeSet::new();
    if gap_start > 0 {
        uncovered.insert(0..gap_start);
    }
    if gap_end < extent {
        uncovered.insert(gap_end..extent);
    }

    [
        (
            "unanalysed gap",
            full_coverage.clone(),
            std::iter::once(gap_start..gap_end).collect(),
            Vec::new(),
        ),
        ("uncovered gap", uncovered, Vec::new(), Vec::new()),
        (
            "FitRegion split",
            full_coverage,
            Vec::new(),
            vec![
                FitRegion::new(0, gap_start, 1.0),
                FitRegion::new(gap_end, extent, 1.0),
            ],
        ),
    ]
}

fn gap_test_analysis(
    beats: Vec<(u64, Option<f32>)>,
    coverage: RangeSet<u64>,
    unanalysed: Vec<std::ops::Range<u64>>,
    regions: Vec<FitRegion>,
    extent: u64,
) -> TrackAnalysis {
    let artifact = BeatArtifact::with_regions(consts::BPM, beats, Vec::new(), regions);
    TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(AnalysisToken::from("track-42"))
        .source_sample_rate(NonZeroU32::new(consts::RATE_48).expect("invariant: rate is set"))
        .coverage(coverage)
        .beat(BeatSnapshot::new(artifact, BeatState::Final, unanalysed))
        .extent(extent)
        .revision(7)
        .build()
}

fn assert_gap_blocks_extrapolation(
    beats: &[(u64, Option<f32>)],
    gap: std::ops::Range<u64>,
    extent_beats: u64,
    is_intro: bool,
    want_ord: i64,
) {
    let p = consts::PERIOD_48;
    for (label, cov, unanalysed, regions) in
        gap_boundary_cases(gap.start * p, gap.end * p, extent_beats * p)
    {
        let a = gap_test_analysis(beats.to_vec(), cov, unanalysed, regions, extent_beats * p);
        assert!(
            a.beat()
                .and_then(BeatSnapshot::evidence)
                .is_some_and(states_only_anchor),
            "{label}"
        );
        let model = grid(&a);
        let beats = &model.as_raw().beats;
        let edge = if is_intro {
            beats.first()
        } else {
            beats.last()
        };
        assert_eq!(edge.map(|beat| beat.ordinal), Some(want_ord), "{label}");
    }
}

#[kithara::test(native)]
fn outro_extrapolation_does_not_gather_inliers_across_boundary_gaps() {
    let beats: Vec<_> = measured_frames(0..24)
        .into_iter()
        .chain(measured_frames(31..32))
        .collect();
    assert_gap_blocks_extrapolation(&beats, 24..31, 64, false, 31);
}

#[kithara::test(native)]
fn intro_extrapolation_does_not_gather_inliers_across_boundary_gaps() {
    let beats: Vec<_> = measured_frames(16..17)
        .into_iter()
        .chain(measured_frames(24..48))
        .collect();
    assert_gap_blocks_extrapolation(&beats, 17..24, 48, true, 0);
}

#[kithara::test(native)]
fn empty_coverage_blocks_extrapolation_and_central_four_meter() {
    let artifact = BeatArtifact::new(
        consts::BPM,
        measured_frames(24..64),
        measured_frames(24..64).into_iter().step_by(4).collect(),
    );
    let analysis = TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(AnalysisToken::from("track-empty-cov"))
        .source_sample_rate(NonZeroU32::new(consts::RATE_48).expect("invariant: rate is non-zero"))
        .beat(BeatSnapshot::new(artifact, BeatState::Final, Vec::new()))
        .extent(64 * consts::PERIOD_48)
        .revision(7)
        .build();
    assert!(
        analysis
            .beat()
            .and_then(BeatSnapshot::evidence)
            .is_some_and(states_only_anchor)
    );
    let model = grid(&analysis);
    assert_eq!(model.as_raw().beats.len(), 40);
    assert_eq!(model.as_raw().meter, None);
}

#[kithara::test(native)]
fn central_four_bar_anchor_rejects_truncated_fourth_bar() {
    let downbeats = [3, 7, 11, 15].map(|b| b * consts::PERIOD_48);
    assert_eq!(
        grid48(
            &steady_frames(0..16),
            &downbeats,
            Some(16 * consts::PERIOD_48)
        )
        .as_raw()
        .meter,
        None
    );
    assert_eq!(
        meter_pair(&grid48(
            &steady_frames(0..19),
            &downbeats,
            Some(19 * consts::PERIOD_48)
        )),
        Some((4, 3))
    );
}

/// Sparse later observations establish the global vote without another
/// complete window.
#[kithara::test(native)]
fn central_four_bar_anchor_rejects_contradictory_half_vote_window() {
    let check = |bs: &[u64], dbs: &[u64], end: u64| {
        let frames: Vec<u64> = dbs.iter().map(|&b| b * consts::PERIOD_48).collect();
        meter_pair(&grid48(bs, &frames, Some(end * consts::PERIOD_48)))
    };

    let split: Vec<u64> = steady_frames(0..16)
        .into_iter()
        .chain((20..56).step_by(4).map(|beat| beat * consts::PERIOD_48))
        .collect();
    let supported = [0, 4, 8, 12, 20, 24, 28, 32, 36, 40, 44, 48, 52];
    let conflicting = [
        0, 4, 8, 9, 10, 11, 12, 13, 20, 24, 28, 32, 36, 40, 44, 48, 52,
    ];
    assert_eq!(
        crate::artifact::meter::voted_bar(conflicting.iter().copied()),
        Some((4, 0))
    );
    assert_eq!(
        conflicting
            .iter()
            .filter(|&&beat| beat < 16 && beat % 4 == 0)
            .count(),
        4
    );
    assert_eq!(
        conflicting
            .iter()
            .filter(|&&beat| beat < 16 && beat % 4 != 0)
            .count(),
        4
    );
    let conflicting = conflicting.map(|beat| u64::try_from(beat).expect("nonnegative ordinal"));
    assert_eq!(check(&split, &supported, 56), Some((4, 0)));
    assert_eq!(check(&split, &conflicting, 56), None);
}

#[kithara::test(native)]
fn midtrack_breakdown_phase_flip_does_not_override_global_majority_meter() {
    let dbs: Vec<u64> = (0..48u64)
        .step_by(4)
        .chain([50, 54, 58, 62, 66, 70])
        .chain((80..128u64).step_by(4))
        .map(|b| b * consts::PERIOD_48)
        .collect();
    assert_eq!(
        meter_pair(&grid48(&steady_frames(0..128), &dbs, None)),
        Some((4, 32))
    );
}

#[kithara::test(native)]
fn globally_contradictory_downbeats_do_not_promote_minority_midpoint_run() {
    let dbs = [
        0, 2, 4, 6, 10, 14, 17, 21, 31, 35, 39, 43, 49, 53, 58, 62, 64, 68,
    ]
    .map(|b| b * consts::PERIOD_48);
    assert_eq!(meter_pair(&grid48(&steady_frames(0..80), &dbs, None)), None);
}

/// Steady tempos extrapolate the full 32-beat horizon. The last 32 markers of
/// the second fixture run 3,072/31 frames longer per interval. The fit resolves
/// that tempo step, so its outro also keeps the full horizon at that tempo.
#[kithara::test(native)]
fn extrapolation_keeps_the_full_horizon_at_steady_and_resolved_tempos() {
    for (bpm, period) in [(90.0_f64, 32_000_u64), (144.0_f64, 20_000_u64)] {
        let beats: Vec<(u64, Option<f32>)> = (0..64u64).map(|i| (i * period, Some(0.9))).collect();
        let steady = artifact_analysis(
            consts::RATE_48,
            BeatArtifact::new(bpm, beats, Vec::new()),
            Some(120 * period),
            BeatState::Final,
        );
        assert_eq!(
            steady
                .beat()
                .and_then(BeatSnapshot::evidence)
                .map(crate::artifact::BeatEvidence::extrapolated),
            Some(std::slice::from_ref(&(64..96))),
            "expected full 32-beat horizon at {bpm} BPM"
        );
    }

    let period = 32_000_u64;
    let ramped_beats: Vec<(u64, Option<f32>)> = (0..96u64)
        .map(|i| {
            let offset = if i < 64 {
                0_i64
            } else {
                -1_536_i64 + i64::try_from((i - 64) * 3_072 / 31).expect("offset fits i64")
            };
            let frame = u64::try_from(
                1_000_i64 + i64::try_from(i * period).expect("frame fits i64") + offset,
            )
            .expect("positive frame");
            (frame, Some(0.9))
        })
        .collect();
    let stepped = artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(90.0, ramped_beats, Vec::new()),
        Some(140 * period),
        BeatState::Final,
    );
    assert_eq!(stepped.grid_support().inlier_beats(), Some(96));
    let evidence = stepped
        .beat()
        .and_then(BeatSnapshot::evidence)
        .expect("outro extrapolated");
    assert_eq!(evidence.extrapolated(), std::slice::from_ref(&(96..128)));
    let model = BeatGridModel::try_from(&stepped).expect("the pass states a grid");
    let rate = f64::from(consts::RATE_48);
    let closing_period = (period.to_f64().expect("period fits f64") + 3_072.0 / 31.0) / rate;
    assert!(
        (tempos(&model).last().expect("closing tempo") - 60.0 / closing_period).abs() < 0.05,
        "the outro follows the resolved closing tempo"
    );
}

fn detector_quantized_frames(count: u32, tempo: f64, origin_seconds: f64) -> Vec<u64> {
    const DETECTOR_FPS: f64 = 50.0;
    (0..count)
        .map(|beat| {
            let at = origin_seconds + f64::from(beat) * 60.0 / tempo;
            let rounded = (at * DETECTOR_FPS).round() / DETECTOR_FPS;
            (rounded * f64::from(consts::RATE_48))
                .round()
                .to_u64()
                .expect("a beat before the media end is a frame")
        })
        .collect()
}

fn off_global_lattice(beats: &[GridBeat]) -> bool {
    let first = beats[0];
    let last = *beats.last().expect("fitted beats");
    let span = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("ordinal span");
    let period = (last.at - first.at) / span;
    beats.iter().any(|beat| {
        let ordinal = (beat.ordinal - first.ordinal).to_f64().expect("ordinal");
        (beat.at - (first.at + ordinal * period)).abs() > 0.010
    })
}

/// Detector-frame gaps of 0.46 s and 0.48 s are quantization.
/// These gaps are not tempo drift.
#[kithara::test(native)]
fn quantized_127_14_markers_snap_to_one_lattice() {
    const TEMPO: f64 = 127.14;
    let beats = detector_quantized_frames(80, TEMPO, 2.0);
    let model = grid(&artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(
            TEMPO,
            beats.iter().map(|frame| (*frame, Some(1.0))).collect(),
            Vec::new(),
        ),
        beats
            .last()
            .map(|frame| *frame + u64::from(consts::RATE_48)),
        BeatState::Final,
    ));
    let kept = &model.as_raw().beats;
    assert!(
        kept.len() >= 80,
        "quantized steady markers stay on the grid"
    );
    assert!(
        !off_global_lattice(kept),
        "quantized 127.14 BPM must stay on one lattice"
    );
    for tempo in tempos(&model) {
        assert!(
            (tempo - TEMPO).abs() < 0.2,
            "local rate {tempo} inherited detector-frame modulation"
        );
        assert!(
            (tempo - 125.0).abs() > 1.0 && (tempo - 130.434_782_608_7).abs() > 1.0,
            "local rate {tempo} latched to a detector gap"
        );
    }
}

/// A detector reads beats on its own frame clock, and onsets of 0 to 40 ms
/// move each frame correction. A 32-beat window then holds two or three
/// corrections at changing places. They are quantization: the track stays on
/// one lattice.
#[kithara::test(native)]
fn moving_frame_corrections_keep_a_steady_track_on_one_lattice() {
    const DETECTOR_FPS: f64 = 50.0;
    const TEMPO: f64 = 130.0;
    let beats: Vec<u64> = (0..320_u32)
        .map(|beat| {
            let onset = f64::from(beat * 37 % 11) * 0.004;
            let at = 0.12 + f64::from(beat) * 60.0 / TEMPO + onset;
            let rounded = (at * DETECTOR_FPS).round() / DETECTOR_FPS;
            (rounded * f64::from(consts::RATE_48))
                .round()
                .to_u64()
                .expect("a beat before the media end is a frame")
        })
        .collect();
    let model = grid(&artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(
            TEMPO,
            beats.iter().map(|frame| (*frame, Some(1.0))).collect(),
            Vec::new(),
        ),
        beats
            .last()
            .map(|frame| *frame + u64::from(consts::RATE_48)),
        BeatState::Final,
    ));
    let kept = &model.as_raw().beats;
    assert!(
        kept.len() >= beats.len(),
        "quantized steady markers stay on the grid"
    );
    assert!(
        !off_global_lattice(kept),
        "moving frame corrections must stay on one lattice"
    );
    for tempo in tempos(&model) {
        assert!(
            (tempo - TEMPO).abs() < 0.2,
            "local rate {tempo} inherited detector-frame modulation"
        );
    }
}

/// A ramp can stay inside the 40 ms snap band while 32-beat windows drift.
#[kithara::test(native)]
fn a_tempo_ramp_beyond_window_drift_keeps_piecewise_geometry() {
    let mut at = 0.0;
    let beats: Vec<u64> = (0..96)
        .map(|beat| {
            let frame = (at * f64::from(consts::RATE_48))
                .round()
                .to_u64()
                .expect("ramp frame");
            let period = 0.5 + 0.002 * f64::from(beat) / 95.0;
            at += period;
            frame
        })
        .collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));
    let tempos = tempos(&model);
    let opening = tempos[0];
    let closing = *tempos.last().expect("closing tempo");
    assert!(
        (opening - closing).abs() > 0.15,
        "ramp kept one tempo {opening} -> {closing}"
    );
    assert!(
        off_global_lattice(&model.as_raw().beats),
        "ramp windows above 10 ms cannot share one lattice"
    );
}

/// A 1 ms period step stays inside 40 ms residuals.
/// The step still exceeds 10 ms of accumulated drift on each 32-beat side of the boundary.
#[kithara::test(native)]
fn a_small_boundary_tempo_step_keeps_both_periods() {
    let mut frame = 0_u64;
    let beats: Vec<u64> = (0..96)
        .map(|beat| {
            let current = frame;
            frame += if beat < 48 { 24_000 } else { 24_048 };
            current
        })
        .collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));
    let tempos = tempos(&model);
    let opening = tempos[0];
    let closing = *tempos.last().expect("closing tempo");
    assert!((opening - 120.0).abs() < 0.1, "opens at {opening} BPM");
    assert!(
        (closing - 60.0 / 0.501).abs() < 0.1,
        "ends at {closing} BPM"
    );
    assert!(
        off_global_lattice(&model.as_raw().beats),
        "a boundary step above 10 ms cannot share one lattice"
    );
}

#[kithara::test(native)]
fn a_small_tempo_island_cannot_hide_behind_agreeing_edge_windows() {
    let mut frame = 0_u64;
    let beats: Vec<u64> = (0..256)
        .map(|ordinal| {
            let current = frame;
            frame += if (80..176).contains(&ordinal) {
                24_048
            } else {
                24_000
            };
            current
        })
        .collect();
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));
    assert!(
        off_global_lattice(&model.as_raw().beats),
        "separated interior windows must retain the tempo island"
    );
    let local = tempos(&model);
    assert!(local.iter().any(|bpm| (*bpm - 60.0 / 0.501).abs() < 0.1));
    assert!((local[0] - 120.0).abs() < 0.1);
    assert!((local.last().expect("closing tempo") - 120.0).abs() < 0.1);
}

/// A drifting window that starts inside the first 16 markers of a 41-marker
/// stretch still splits the stretch at its middle. The window starts at beat 8;
/// the tempo changes at beat 12 or at beat 20.
#[kithara::test(native)]
fn a_drift_window_inside_the_first_16_markers_still_splits() {
    for change in [12_u64, 20] {
        let mut frame = 0_u64;
        let beats: Vec<u64> = (0..41)
            .map(|beat| {
                let current = frame;
                frame += if beat < change { 24_000 } else { 24_096 };
                current
            })
            .collect();
        let model = grid(&analysis(
            consts::RATE_48,
            &beats,
            &[],
            None,
            BeatState::Final,
        ));
        assert!(
            off_global_lattice(&model.as_raw().beats),
            "a drift window at beat 8 must split, change at {change}"
        );
        let local = tempos(&model);
        assert!(
            (local.last().expect("closing tempo") - 60.0 / 0.502).abs() < 0.1,
            "change at {change}"
        );
        if change == 20 {
            assert!((local[0] - 120.0).abs() < 0.1);
        }
    }
}

/// A window drift of exactly 10 ms over 32 beats keeps one lattice. One more
/// frame per interval splits the stretch. The track starts at frame 96,000,
/// where the unrounded drift of the first case lands just above the limit.
#[kithara::test(native)]
fn window_drift_at_ten_milliseconds_splits_only_beyond_the_limit() {
    for (interval, splits) in [(24_015, false), (24_016, true)] {
        let mut frame = 96_000_u64;
        let beats: Vec<u64> = (0..128)
            .map(|beat| {
                let current = frame;
                frame += if beat < 64 { 24_000 } else { interval };
                current
            })
            .collect();
        let model = grid(&analysis(
            consts::RATE_48,
            &beats,
            &[],
            None,
            BeatState::Final,
        ));
        let local = tempos(&model);
        let spread = (local[0] - local.last().expect("closing tempo")).abs();
        if splits {
            assert!(
                spread > 0.05,
                "{interval}-frame intervals must split, spread {spread}"
            );
        } else {
            assert!(
                spread < 0.01,
                "{interval}-frame intervals keep one lattice, spread {spread}"
            );
        }
    }
}

/// A repeated marker right after the split keeps its beat. The stretch splits
/// between distinct beats, and the seam keeps its spacing. The track starts at
/// frame 96,000, and the repeated marker still counts as a second sample of its
/// beat in the line fit, so the left line carries a bias below 0.5 ppm.
#[kithara::test(native)]
fn a_repeated_marker_at_the_split_does_not_add_a_beat() {
    let mut frame = 96_000_u64;
    let mut beats: Vec<u64> = Vec::new();
    for beat in 0..41 {
        beats.push(frame);
        if beat == 20 {
            beats.push(frame + 1);
        }
        frame += if beat < 20 { 24_000 } else { 24_096 };
    }
    let model = grid(&analysis(
        consts::RATE_48,
        &beats,
        &[],
        None,
        BeatState::Final,
    ));
    let kept = &model.as_raw().beats;
    assert_eq!(kept.len(), 41, "a repeated marker must keep its beat");
    for pair in kept.windows(2) {
        let gap = pair[1].at - pair[0].at;
        assert!(
            (gap - 0.5).abs() < 1e-5 || (gap - 0.502).abs() < 1e-5,
            "seam gap {gap} between beats {} and {}",
            pair[0].ordinal,
            pair[1].ordinal
        );
    }
}

/// Two 32-marker runs with opposing tempo slopes of 72 frames per beat share one
/// stretch, because neither run has a complete drift window. The closing edge
/// disagrees with the stretch line, so the outro horizon shortens to 26 beats.
#[kithara::test(native)]
fn extrapolation_horizon_shortens_when_the_edge_disagrees_with_the_stretch() {
    let period = 24_000_u64;
    let beats: Vec<(u64, Option<f32>)> = (0..65_u64)
        .filter(|&ordinal| ordinal != 32)
        .map(|ordinal| {
            let (index, sign) = if ordinal < 32 {
                (i64::try_from(ordinal).expect("ordinal fits i64"), -1_i64)
            } else {
                (
                    i64::try_from(ordinal - 33).expect("ordinal fits i64"),
                    1_i64,
                )
            };
            let offset = sign * (72 * index - 1_116);
            let frame = u64::try_from(
                1_000_i64 + i64::try_from(ordinal * period).expect("frame fits i64") + offset,
            )
            .expect("positive frame");
            (frame, Some(0.9))
        })
        .collect();
    let analysis = artifact_analysis(
        consts::RATE_48,
        BeatArtifact::new(consts::BPM, beats, Vec::new()),
        Some(120 * period),
        BeatState::Final,
    );
    assert_eq!(analysis.grid_support().inlier_beats(), Some(64));
    let evidence = analysis
        .beat()
        .and_then(BeatSnapshot::evidence)
        .expect("outro extrapolated");
    assert_eq!(evidence.extrapolated(), std::slice::from_ref(&(65..91)));
}
