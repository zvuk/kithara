use kithara_command::Outcome;
use kithara_sampler::{
    BlockRange, Projected, Refusal, Sampler, SamplerConfig, SessionFrame, SlotId, Start, Voices,
};
use kithara_test_utils::kithara;

use super::support::{RATE, count, hz, mono_clip, output};

#[kithara::test]
fn live_owns_the_last_voice_before_a_cycle_at_the_same_frame() {
    let clip = mono_clip(&[0.5; 16], hz(RATE));
    let config = SamplerConfig::builder()
        .voices(count(1))
        .initial_slots(vec![Some(clip.into())])
        .build();
    let (mut live, mut render) = Sampler::new(config)
        .expect("valid bank")
        .split_resident()
        .expect("resident");
    let (id, _) = live
        .trigger_at(
            &output(0, 0, 0),
            SessionFrame::new(3),
            Start::new(SlotId(0)),
        )
        .expect("live");
    let attack = render.attack(3, 0, SlotId(0), 0.5).expect("identity");
    assert_ne!(id, attack.voice());
    let mut left = [0.0; 7];
    let mut right = left;
    let report = render
        .render_projected(
            &output(0, 0, 7),
            &mut [&mut left, &mut right],
            &[attack],
            BlockRange::First,
        )
        .expect("stereo");
    let receipt: Outcome<Voices> = live.receipts().next().expect("receipt").into();
    assert!(matches!(receipt, Outcome::Applied { .. }));
    assert_eq!(report.last_failure().copied(), Some((0, Refusal::Voices)));
    assert_eq!(report.refusals(), 1);
    assert_eq!(report.active_buses(), 1);
    assert_eq!(left, [0.0, 0.0, 0.0, 0.5, 0.5, 0.5, 0.5]);
    assert_eq!(left, right);
}

#[kithara::test]
fn invalid_group_rolls_back_before_the_next_cycle() {
    let clip = mono_clip(&[1.0; 16], hz(RATE));
    let config = SamplerConfig::builder()
        .voices(count(2))
        .initial_slots(vec![Some(clip.into())])
        .slots(count(2))
        .build();
    let (_live, mut render) = Sampler::new(config).expect("bank").split();
    let events: [Projected; 3] = [(0, 0), (0, 1), (1, 0)].map(|(group, slot)| {
        render
            .attack(1, group, SlotId(slot), 0.25)
            .expect("identity")
    });
    let mut left = [0.0; 3];
    let mut right = left;
    let report = render
        .render_projected(
            &output(0, 0, 3),
            &mut [&mut left, &mut right],
            &events,
            BlockRange::First,
        )
        .expect("stereo");
    assert_eq!(
        report.last_failure().copied(),
        Some((0, Refusal::Unbound(SlotId(1))))
    );
    assert_eq!(report.active_voices(), 1);
    assert_eq!(left, [0.0, 0.25, 0.25]);
}
