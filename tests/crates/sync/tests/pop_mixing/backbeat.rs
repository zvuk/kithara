use kithara_integration_tests::cochlea::phase::{
    Attack, Deck, Percussion, PhaseReport, measure_with_twin,
};
use kithara_test_fixtures::analysis_beat_fixtures::pop_backbeats;

pub(super) fn reports() -> [PhaseReport; 2] {
    let rate = 48_000_u32;
    let beats: Vec<_> = (0..=16).map(|beat| i64::from(beat) * 24_000).collect();
    let attacks: Vec<_> = beats[1..16]
        .iter()
        .step_by(2)
        .map(|&host| Attack {
            source: u64::try_from(host).expect("nonnegative Host frame"),
            consumed: Some(host),
            host,
        })
        .collect();
    let pcm = pop_backbeats();
    let deck = Deck {
        profile: Percussion::Backbeat,
        pcm: &pcm,
        attacks: &attacks,
    };
    measure_with_twin(rate, 0..384_000, &beats, [deck; 2])
}
