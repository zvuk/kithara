use kithara_command::{Outcome, Rejection};
use kithara_sampler::{
    Command, Refusal, Response, Sampler, SamplerConfig, SlotConfig, SlotId, Start, SubmitError,
    VoiceFilter,
};
use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;

use super::{
    support::{RATE, Rig, applied_at, config, count, hz, mono_clip, output},
    voices::{play, refused},
};

fn rig4() -> Rig {
    Rig::new(config(4, 16, 16))
}

fn at(frame: i64) -> SessionFrame {
    SessionFrame::new(frame)
}

#[kithara::test]
fn independent_resident_banks_cannot_address_each_others_voices() {
    let bank = || Sampler::new(config(1, 2, 16)).expect("sampler");
    let start = || Start::new(SlotId(0));
    let (mut a, _a_render) = bank().split();
    let (mut b, _b_render) = bank().split();
    let unscoped = a.batch().start(start()).expect("standalone voice");
    let mut other = b.batch();
    other.start(start()).expect("same serial");
    assert!(matches!(
        other.push_resident(Command::Stop(unscoped)),
        Err(SubmitError::Foreign(_))
    ));
    let (mut left, _left_render) = bank().split_resident().expect("left");
    let (mut right, _right_render) = bank().split_resident().expect("right");
    let first = left.batch().start(start()).expect("first voice");
    let mut batch = right.batch();
    let second = batch.start(start()).expect("second voice");
    assert_ne!(first, second);
    assert!(matches!(
        batch.push_resident(Command::Stop(first)),
        Err(SubmitError::Foreign(_))
    ));
    batch
        .push_resident(Command::Stop(second))
        .expect("own voice");
}

#[kithara::test]
fn onset_late_horizon_and_channel_refill_contracts() {
    let mut rig = rig4();
    let (_, seq) = rig
        .control
        .trigger_next(Start::new(SlotId(1)))
        .expect("next");
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    assert_eq!(rig.outcomes(), [(seq, applied_at(0))]);
    let old = output(0, 0, 0);
    let late = rig.control.submit_at(&rig.applied, at(2), vec![]);
    assert!(matches!(late, Err(SubmitError::Late { .. })));
    assert_eq!(rig.render(4), [0.0; 4]);
    let seq = rig
        .control
        .submit_at(&old, at(4), vec![])
        .expect("stale snapshot");
    assert_eq!(rig.render(4), [0.0; 4]);
    assert_eq!(rig.outcomes(), [(seq, Outcome::Rejected(Rejection::Late))]);
    let mut rig = rig4();
    play(&mut rig, 15, 1, |s| s);
    let err = rig
        .control
        .submit_at(&old, at(16), vec![])
        .expect_err("outside horizon");
    assert!(matches!(err, SubmitError::Horizon { limit, .. } if limit == SessionFrame::new(16)));
    assert_eq!(rig.render(15), [0.0; 15]);
    play(&mut rig, 16, 1, |s| s);
    assert_eq!(rig.render(2), [3.0, 7.0]);
    let mut rig = Rig::new(config(1, 2, 64));
    rig.render(4);
    assert!(rig.outcomes().is_empty());
    let (first, second) = (rig.next(Vec::new()), rig.next(Vec::new()));
    let full = rig.control.submit_next(vec![]);
    assert!(matches!(full, Err(SubmitError::Full(_))));
    assert_eq!(rig.render(4), [0.0; 4]);
    assert_eq!(
        rig.outcomes(),
        [(first, applied_at(4)), (second, applied_at(4))]
    );
    assert_eq!(rig.control.available(), 2);
}

#[kithara::test]
fn cancel_and_same_frame_order_contracts() {
    let mut rig = rig4();
    let (_, began) = play(&mut rig, 8, 0, |s| s);
    let cancel = rig.control.cancel(began).expect("cancel");
    assert_eq!(rig.render(16), [0.0; 16]);
    let stale = Outcome::Rejected(Rejection::Stale);
    assert_eq!(rig.outcomes(), [(began, stale), (cancel, applied_at(0))]);
    let mut rig = rig4();
    let (voice, began) = play(&mut rig, 4, 1, |s| s);
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    assert_eq!(rig.render_blocks(&[4, 4]), [0.0; 8]);
    assert_eq!(
        rig.outcomes(),
        [(began, applied_at(4)), (stopped, applied_at(4))]
    );
    let mut rig = rig4();
    let mut batch = rig.control.batch();
    let voice = batch.start(Start::new(SlotId(1))).expect("start");
    let Err(SubmitError::Horizon { commands, .. }) = batch.submit_at(&rig.applied, at(16)) else {
        panic!("outside horizon");
    };
    let stopped = rig.at(4, vec![Command::Stop(voice)]);
    let began = rig.at(4, commands);
    assert_eq!(
        rig.render_blocks(&[4, 4]),
        [0.0, 0.0, 0.0, 0.0, 3.0, 4.0, 5.0, 6.0]
    );
    let unknown = refused(Refusal::Unknown(voice));
    assert_eq!(rig.outcomes(), [(stopped, unknown), (began, applied_at(4))]);
}

#[kithara::test]
fn refused_unbind_restores_the_voice_and_the_slot() {
    let mut rig = rig4();
    let (id, _) = play(&mut rig, 0, 1, |s| s);
    let unbind = Command::Bind {
        slot: SlotId(1),
        backing: None,
    };
    let seq = rig.at(1, vec![unbind, Command::Stop(id)]);
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    assert_eq!(
        rig.outcomes().pop(),
        Some((seq, refused(Refusal::Unknown(id))))
    );
}

#[kithara::test]
fn only_standalone_immediate_cancellation_can_replace_work() {
    let mut rig = rig4();
    let (_, seq) = play(&mut rig, 1, 1, |s| s);
    assert_eq!(rig.render(2), [0.0, 3.0]);
    let first = rig.control.cancel(seq).expect("already applied");
    let second = rig.control.cancel(first).expect("cancel request");
    assert_eq!(rig.render(2), [4.0, 5.0]);
    assert_eq!(
        rig.outcomes(),
        [
            (seq, applied_at(1)),
            (first, applied_at(2)),
            (second, applied_at(2))
        ]
    );
}

#[kithara::test]
fn timed_epoch_survives_submission_and_first_block_races() {
    for (before, after) in [(0, 0), (0, 1), (1, 0)] {
        let mut rig = rig4();
        rig.epoch = 1;
        let old = rig.applied.clone();
        if before > 0 {
            rig.render(before);
        }
        let (_, seq) = rig
            .control
            .trigger_at(&old, at(1), Start::new(SlotId(0)))
            .expect("in horizon");
        if after > 0 {
            assert_eq!(rig.render(after), [0.0]);
        }
        assert_eq!(rig.render(2), [0.0; 2]);
        assert_eq!(rig.outcomes(), [(seq, refused(Refusal::Epoch))]);
    }
}

#[kithara::test]
fn voice_generation_cannot_restart_after_stop() {
    let mut rig = rig4();
    let (id, _) = rig
        .control
        .trigger_next(Start::new(SlotId(0)))
        .expect("start");
    rig.at(1, vec![Command::Stop(id)]);
    let stale = rig.at(3, vec![Command::Stop(id)]);
    assert_eq!(rig.render(2), [1.0, 0.0]);
    let (next, _) = play(&mut rig, 2, 1, |s| s);
    assert_ne!(id, next);
    assert_eq!(rig.render(2), [3.0, 4.0]);
    let refusal = refused(Refusal::Unknown(id));
    assert_eq!(rig.outcomes().pop(), Some((stale, refusal)));
}

#[kithara::test]
fn initial_slots_inherit_at_execution_and_preserve_live_parameters() {
    let clip = mono_clip(&[1.0; 8], hz(RATE));
    let slot = SlotConfig::new(clip.clone()).with_gain(0.5);
    let cfg = SamplerConfig::builder()
        .initial_slots(vec![Some(slot.clone())])
        .build();
    let mut sampler = Sampler::new(cfg).expect("initial bank");
    let start = || Start::new(SlotId(0));
    sampler.control_mut().trigger_next(start()).expect("first");
    let mut out = [1.0; 2];
    sampler
        .mix_into(&output(0, 0, 2), &mut [&mut out])
        .expect("mix");
    assert_eq!(out, [1.5; 2]);
    assert_eq!(sampler.active_voices(), 1);
    let (mut control, mut render) = sampler.split();
    control
        .set_slot(SlotId(0), slot.with_gain(0.25))
        .expect("update");
    let mut batch = control.batch();
    batch.start(start()).expect("inherit");
    batch
        .start(start().with_gain(1.0).with_semitones(12.0))
        .expect("override");
    batch.submit_next().expect("atomic starts");
    render
        .render(&output(0, 2, 2), &mut [&mut out])
        .expect("render");
    assert_eq!(out, [1.75; 2]);
    control.unbind(SlotId(0)).expect("remove");
    render
        .render(&output(0, 4, 2), &mut [&mut out])
        .expect("stop");
    assert_eq!(render.active_voices(), 0);
    assert_eq!(out, [0.0; 2]);
}

#[kithara::test]
fn preparation_checks_channel_bounds_and_slot_defaults() {
    for channels in [0, 1, 2, 8, 9] {
        let config = SamplerConfig::builder().max_channels(channels).build();
        assert_eq!(Sampler::new(config).is_ok(), (1..=8).contains(&channels));
    }
    let slot = SlotConfig::new(mono_clip(&[1.0; 8], hz(RATE))).with_gain(f32::NAN);
    let config = SamplerConfig::builder()
        .initial_slots(vec![Some(slot)])
        .build();
    assert!(matches!(
        Sampler::new(config),
        Err(kithara_sampler::SamplerError::Slot {
            slot: SlotId(0),
            ..
        })
    ));
}

#[kithara::test]
fn backing_replacement_stops_only_its_slot() {
    let slot = SlotConfig::new(mono_clip(&[1.0; 8], hz(RATE)));
    let config = SamplerConfig::builder()
        .initial_slots(vec![Some(slot.clone()), Some(slot)])
        .build();
    let mut sampler = Sampler::new(config).expect("bank");
    for slot in [SlotId(0), SlotId(1)] {
        sampler
            .control_mut()
            .trigger_next(Start::new(slot))
            .expect("trigger");
    }
    let mut out = [0.0; 2];
    sampler
        .render(&output(0, 0, 2), &mut [&mut out])
        .expect("both");
    assert_eq!(out, [2.0; 2]);
    let replacement = SlotConfig::new(mono_clip(&[3.0; 8], hz(RATE)));
    sampler
        .control_mut()
        .set_slot(SlotId(0), replacement)
        .expect("replace");
    sampler
        .render(&output(0, 2, 2), &mut [&mut out])
        .expect("other slot");
    assert_eq!(out, [1.0; 2]);
    assert_eq!(sampler.active_voices(), 1);
}

#[kithara::test]
fn only_implicit_capacity_grows_to_fit_the_initial_bank() {
    let slot = SlotConfig::new(mono_clip(&[1.0; 8], hz(RATE)));
    for capacity in [1, 64] {
        let required = capacity + 1;
        let bank = vec![Some(slot.clone()); required];
        let config = SamplerConfig::builder()
            .slots(count(capacity))
            .initial_slots(bank.clone())
            .build();
        assert!(
            matches!(Sampler::new(config), Err(kithara_sampler::SamplerError::Slots { required: n, capacity: limit }) if n == required && limit == capacity)
        );
        let config = SamplerConfig::builder().initial_slots(bank).build();
        let mut sampler = Sampler::new(config).expect("automatic capacity");
        sampler
            .control_mut()
            .trigger_next(Start::new(SlotId(capacity)))
            .expect("last slot");
        let mut out = [0.0; 1];
        sampler
            .render(&output(0, 0, 1), &mut [&mut out])
            .expect("first frame");
        assert_eq!(out, [1.0]);
    }
}

#[kithara::test]
fn retry_keeps_dependent_commands_and_the_original_handle() {
    let mut rig = Rig::new(config(2, 1, 16));
    let mut batch = rig.control.batch();
    let voice = batch.start(Start::new(SlotId(0))).expect("start");
    batch
        .push(Command::Gain { voice, gain: 0.5 })
        .expect("gain");
    let Err(SubmitError::Full(commands)) = batch.submit_next() else {
        panic!("initial binding holds the only credit");
    };
    rig.render(1);
    assert!(rig.outcomes().is_empty());
    let mut other = rig4();
    let Err(SubmitError::Foreign(commands)) = other.control.submit_next(commands) else {
        panic!("foreign retry");
    };
    let Err(SubmitError::Late { commands, .. }) =
        rig.control.submit_at(&rig.applied, at(0), commands)
    else {
        panic!("late retry");
    };
    let seq = rig.control.submit_next(commands).expect("retry");
    assert_eq!(rig.render(2), [0.5, 1.0]);
    assert_eq!(rig.outcomes(), [(seq, applied_at(1))]);
    rig.control.stop_next(voice).expect("original handle");
    assert_eq!(rig.render(1), [0.0]);
}

#[kithara::test]
fn initial_filters_use_the_output_sample_rate() {
    let clip = mono_clip(&[1.0; 32], hz(16_000));
    let slot =
        SlotConfig::new(clip).with_filter(VoiceFilter::svf(Response::LowPass, 12_000.0, 0.7));
    let cfg = SamplerConfig::builder()
        .initial_slots(vec![Some(slot)])
        .build();
    let mut sampler = Sampler::new(cfg).expect("mixed rates");
    let start = Start::new(SlotId(0));
    sampler.control_mut().trigger_next(start).expect("trigger");
    let mut out = [0.0; 4];
    sampler
        .render(&output(0, 0, 4), &mut [&mut out])
        .expect("48 kHz");
    assert_eq!(sampler.active_voices(), 1);
    assert!(out.iter().any(|&sample| sample != 0.0));
}

#[kithara::test]
fn initial_filter_above_output_nyquist_refuses_the_trigger() {
    let clip = mono_clip(&[1.0; 32], hz(RATE));
    let filter = VoiceFilter::svf(Response::LowPass, 12_000.0, 0.7);
    let slot = SlotConfig::new(clip).with_filter(filter);
    let cfg = SamplerConfig::builder()
        .initial_slots(vec![Some(slot)])
        .build();
    let mut sampler = Sampler::new(cfg).expect("mixed rates");
    let (voice, _) = sampler
        .control_mut()
        .trigger_next(Start::new(SlotId(0)))
        .expect("trigger");
    let block =
        OutputContext::new(at(0)..at(4), hz(16_000), SessionEpoch::new(0), None).expect("16 kHz");
    let mut out = [0.0; 4];
    sampler.render(&block, &mut [&mut out]).expect("render");
    let receipt = sampler.control_mut().receipts().next().expect("refusal");
    assert_eq!(receipt.outcome(), &refused(Refusal::Filter(voice)));
    assert_eq!(out, [0.0; 4]);
}

#[kithara::test]
fn replacement_requires_the_applied_registration_and_epoch() {
    let mut rig = rig4();
    let (id, seq) = rig
        .control
        .trigger_next(Start::new(SlotId(0)))
        .expect("start");
    assert_eq!(rig.render(1), [1.0]);
    let receipt = rig
        .control
        .receipts()
        .find(|r| r.seq() == seq)
        .expect("start receipt");
    let old = receipt.started(id).expect("applied start");
    let mut other = rig4();
    other
        .control
        .trigger_next(Start::new(SlotId(0)))
        .expect("local");
    assert_eq!(other.render(1), [1.0]);
    let mut batch = other.control.batch();
    assert!(matches!(
        batch.start_replacing(Start::new(SlotId(1)), old.clone()),
        Err(SubmitError::Foreign(_))
    ));
    drop(batch);
    assert_eq!(other.render(2), [2.0, 3.0]);
    rig.epoch = 1;
    let mut batch = rig.control.batch();
    let new = batch
        .start_replacing(Start::new(SlotId(1)), old)
        .expect("pair");
    let seq = batch.submit_next().expect("next");
    assert_eq!(rig.render(2), [2.0, 3.0]);
    let receipt = rig.control.receipts().next().expect("refusal");
    assert_eq!(receipt.seq(), seq);
    assert_eq!(receipt.outcome(), &refused(Refusal::Epoch));
    assert!(receipt.started(new).is_none());
    assert_eq!(receipt.skipped_releases().next(), None);
}

#[kithara::test]
fn rejected_replacement_discards_skips_and_preserves_retry_identity() {
    let mut rig = rig4();
    let (id, _) = play(&mut rig, 0, 1, |s| s);
    assert_eq!(rig.render(4), [3.0, 4.0, 5.0, 6.0]);
    let old = rig
        .control
        .receipts()
        .find_map(|r| r.started(id))
        .expect("start");
    let mut batch = rig.control.batch();
    let new = batch
        .start_replacing(Start::new(SlotId(0)), old)
        .expect("pair");
    batch.push(Command::Release(id)).expect("strict");
    let SubmitError::Late { commands, .. } =
        batch.submit_at(&rig.applied, at(3)).expect_err("late")
    else {
        panic!("expected late submission");
    };
    let seq = rig.next(commands);
    assert_eq!(rig.render(1), [0.0]);
    let receipt = rig.control.receipts().next().expect("refusal");
    assert_eq!(receipt.seq(), seq);
    assert_eq!(receipt.outcome(), &refused(Refusal::Unknown(id)));
    assert!(receipt.started(new).is_none());
    assert_eq!(receipt.skipped_releases().next(), None);
}

#[kithara::test]
fn retry_reports_each_skipped_release_in_command_order() {
    let mut rig = rig4();
    let mut batch = rig.control.batch();
    let first = batch.start(Start::new(SlotId(1))).expect("first");
    let second = batch.start(Start::new(SlotId(1))).expect("second");
    let seq = batch.submit_next().expect("starts");
    assert_eq!(rig.render(4), [6.0, 8.0, 10.0, 12.0]);
    let receipt = rig
        .control
        .receipts()
        .find(|r| r.seq() == seq)
        .expect("starts");
    let mut batch = rig.control.batch();
    let mut replace = |id| {
        batch
            .start_replacing(Start::new(SlotId(0)), receipt.started(id).expect("old"))
            .expect("pair")
    };
    let a = replace(second);
    let b = replace(first);
    let SubmitError::Late { commands, .. } =
        batch.submit_at(&rig.applied, at(3)).expect_err("late")
    else {
        panic!("expected late submission");
    };
    let seq = rig.next(commands);
    assert_eq!(rig.render(2), [2.0, 4.0]);
    let receipt = rig.control.receipts().next().expect("retry");
    assert_eq!(receipt.seq(), seq);
    assert_eq!(receipt.outcome(), &applied_at(4));
    assert!(receipt.started(a).is_some() && receipt.started(b).is_some());
    assert!(receipt.skipped_releases().eq([second, first]));
}
