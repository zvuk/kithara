use std::{collections::BTreeMap, num::NonZeroU32};

use kithara::{
    platform::time::Duration,
    signal::{AudioSpec, SessionEpoch, SessionFrame, SourceSpan},
    sync::{SessionAnchor, SessionBeat},
    warp::{BeatGridId, BeatGridRevision, BeatGridSnapshot},
};
use kithara_integration_tests::{
    cochlea::phase::{Attack, Deck, Percussion, Verdict, measure_phase, measure_with_twin},
    kithara,
};
use num_traits::AsPrimitive;

use super::{
    ConsumedInterval, PhaseNotes, RATE, SourceIdentity, beat_frame, kick_pcm, mapped_attacks,
};

const START: i64 = 1_234_567;
const BEAT: i64 = 24_000;
const DELAY: i64 = 960;

fn queue_control() -> ([i64; 17], Vec<Attack>) {
    let rate = NonZeroU32::new(RATE).expect("queue rate");
    let anchor = SessionAnchor::new(
        SessionFrame::new(START),
        SessionBeat::new(32.0).expect("Host beat"),
        2.0,
        rate,
    )
    .expect("Host anchor");
    let grid = BeatGridSnapshot::session(
        BeatGridId::allocate().expect("Host grid id"),
        BeatGridRevision::first(),
        SessionEpoch::new(0),
        anchor,
        None,
    );
    let beats = std::array::from_fn(|i| beat_frame(&grid, (32 + i).as_()));
    let interval = ConsumedInterval {
        identity: SourceIdentity {
            spec: AudioSpec::stereo(rate),
            source_revision: 1,
            media_origin: Some(Duration::from_secs(2)),
        },
        segment: 1,
        transport_revision: None,
        source: SourceSpan::new(96_000, 672_000, rate, 384_000).expect("1.5x consumed span"),
    };
    let notes = PhaseNotes {
        provenance: "synthetic 80 BPM".into(),
        profile: Percussion::Kick,
        attacks: (1..=13_u32)
            .map(|i| (u64::from(i) * 36_000, 32 + i64::from(i)))
            .collect(),
    };
    let slices = BTreeMap::from([(START, interval)]);
    let attacks = mapped_attacks(&notes, &slices, &grid, &(beats[0]..beats[16]));
    assert_eq!(attacks.len(), notes.attacks.len());
    for (attack, &(source, beat)) in attacks.iter().zip(&notes.attacks) {
        assert_eq!(attack.source, source);
        assert_eq!(attack.host, START + (beat - 32) * BEAT);
        assert_eq!(attack.consumed, Some(attack.host));
    }
    (beats, attacks)
}

fn kicks() -> impl Iterator<Item = i64> {
    (1..=13).map(|i| START + i * BEAT)
}

#[kithara::test(native)]
fn real_music_phase_queue_measures_twenty_ms_against_host() {
    let (beats, attacks) = queue_control();
    let range = beats[0]..beats[16];
    let pcm = kick_pcm(&range, kicks());
    let deck = Deck {
        profile: Percussion::Kick,
        pcm: &pcm,
        attacks: &attacks,
    };
    let [aligned, shifted] = measure_with_twin(RATE, range.clone(), &beats, [deck; 2]);
    assert!(
        aligned.discriminates_20ms(&shifted),
        "{aligned:?} {shifted:?}"
    );
    let window = &aligned.windows[0];
    assert_eq!(window.frames, range);
    assert_eq!(window.verdict, Verdict::Passed);
    assert_eq!(window.mutual, [0; 13]);
    let twin = &shifted.windows[0];
    assert!(!shifted.complete);
    assert_eq!(twin.verdict, Verdict::Failed);
    assert_eq!(twin.sides[0].offsets, [0; 13]);
    assert_eq!(twin.sides[1].offsets, [DELAY; 13]);
    assert_eq!(twin.mutual, [DELAY; 13]);
    assert_eq!(twin.mutual_p95, Some(960));

    let late = kick_pcm(&range, kicks().map(|at| at + DELAY));
    let both = measure_phase(RATE, range, &beats, &[Deck { pcm: &late, ..deck }; 2]);
    let window = &both.windows[0];
    assert!(!both.complete);
    assert_eq!(window.verdict, Verdict::Failed);
    assert_eq!(window.mutual_p95, Some(0));
    for side in &window.sides {
        assert_eq!(side.offsets, [DELAY; 13]);
    }
}

#[kithara::test(native)]
#[case::half_beat(BEAT / 2, BEAT, 13)]
#[case::one_beat(BEAT, BEAT, 13)]
#[case::two_beats(2 * BEAT, BEAT, 13)]
#[case::half_tempo(0, 2 * BEAT, 7)]
#[case::double_tempo(0, BEAT / 2, 25)]
fn real_music_phase_queue_rejects_shift_or_octave(
    #[case] delay: i64,
    #[case] period: i64,
    #[case] count: i64,
) {
    let (beats, attacks) = queue_control();
    let range = beats[0]..beats[16];
    let hits: Vec<_> = (0..count)
        .map(|i| START + BEAT + delay + i * period)
        .collect();
    let outgoing = kick_pcm(&range, kicks());
    let incoming = kick_pcm(&range, hits.iter().copied());
    let decks = [&outgoing, &incoming].map(|pcm| Deck {
        profile: Percussion::Kick,
        pcm,
        attacks: &attacks,
    });
    let [observed, twin] = measure_with_twin(RATE, range.clone(), &beats, decks);
    let window = &observed.windows[0];
    assert_eq!(window.frames, range);
    assert_eq!(window.sides[0].offsets, [0; 13]);
    assert_eq!(window.sides[1].annotations.len(), attacks.len());
    assert_eq!(window.sides[1].candidates, hits);
    assert!(matches!(window.verdict, Verdict::Indeterminate(_)));
    assert!(!observed.complete);
    assert!(!observed.discriminates_20ms(&twin));
}
