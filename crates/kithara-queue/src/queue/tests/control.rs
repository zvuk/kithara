use std::num::NonZeroU32;

use kithara_command::{Live, When};
use kithara_config::ConfigOwner;
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_play::{
    DeckMixSettings, DeckMixSettingsChange, DeckMixerConfig, DeckPass, DeckProtocol, EqBandConfig,
    HostedDeck, Outbox, Pitch, PitchStep, PlayError, Player, Position, Semitones, TrackReceipt,
    TrackSettingsChange, WarpControlsChange, mock,
};
use kithara_render::rt::StreamShape;
use kithara_signal::{FrameCount, SessionFrame};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    Queue, QueueConfig, QueueControl, QueueError, TrackSource, Transition,
    mock::{
        FixtureSource, TestPools, answer_loaded, finish, fixture_uri, load_seq, pending_selection,
        pools, requested_load, selected, with_outbox,
    },
    queue::{
        QueueCommand, state,
        state::tests::{WorkerOwner, worker_owner},
    },
};

#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
fn drive_call(
    queue: &mut Queue<TestPools>,
    control: QueueControl<TestPools>,
    call: impl FnOnce(QueueControl<TestPools>) -> Result<(), QueueError> + Send + 'static,
    mut drain: impl FnMut(&mut Queue<TestPools>),
) -> Result<(), QueueError> {
    let _real_io = kithara_platform::flash::real_io();
    let caller = std::thread::spawn(move || call(control));
    while !caller.is_finished() {
        hang_tick!();
        drain(queue);
        hang_park!(|remaining: Duration| {
            std::thread::park_timeout(remaining.min(Duration::from_millis(1)));
        });
    }
    hang_reset!();
    caller.join().expect("control caller")
}

#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
fn mixer_call(
    queue: &mut Queue<TestPools>,
    mixer: &mut mock::MixerRig,
    loads: &mut mock::DeckRig<TestPools>,
    control: QueueControl<TestPools>,
    call: impl FnOnce(QueueControl<TestPools>) -> Result<(), QueueError> + Send + 'static,
) {
    let before = queue.deck.mix;
    let mut mix = Live::<DeckMixSettings, DeckProtocol>::new(before).expect("applied mix");
    drive_call(queue, control, call, |queue| {
        let output = mock::output(None).get();
        let deck = mixer.ends.snapshot.read();
        let pass = DeckPass {
            mix: *mix.config(),
            suspended: false,
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &output,
            deck,
            tempo_revision: None,
            planned_tempo: &mock::planned_tempo(),
        };
        let mut scope = mixer.ring.scope(mixer.scope).expect("mixer scope");
        let mut out = Outbox::new(&mut scope, &mut loads.dispatcher)
            .in_pass(pass)
            .lend_mix(&mut mix);
        HostedDeck::drain(queue, pass, &mut out);
    })
    .expect("mixer command accepted");
    assert_eq!(
        queue.control().mix_settings(),
        before,
        "mix waits for its receipt"
    );
    let mut left = [0.0; 128];
    let mut right = [0.0; 128];
    mixer
        .block(SessionFrame::new(0), [&mut left, &mut right])
        .expect("real EQ executor block");
    let output = mock::output(None).get();
    let deck = mixer.ends.snapshot.read();
    let mut pass = DeckPass {
        mix: *mix.config(),
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    while let Some(kithara_command::ScopedReceipt::Scope(_, receipt)) = mixer.ring.receipt() {
        hang_tick!();
        let _ = mix.settle(&receipt);
        pass.mix = *mix.config();
        let seq = receipt.seq();
        let (outcome, mut batch) = receipt.into();
        let mut scope = mixer.ring.scope(mixer.scope).expect("mixer scope");
        let mut out = Outbox::new(&mut scope, &mut loads.dispatcher)
            .in_pass(pass)
            .lend_mix(&mut mix);
        HostedDeck::settle(
            queue,
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            pass,
            &mut out,
        );
        hang_reset!();
    }
    let mut scope = mixer.ring.scope(mixer.scope).expect("mixer scope");
    let mut out = Outbox::new(&mut scope, &mut loads.dispatcher)
        .in_pass(pass)
        .lend_mix(&mut mix);
    HostedDeck::tick(queue, pass, &mut out);
}

#[kithara::test(native)]
fn a_handle_clone_sees_the_replacement_band_array(#[by_ref] worker_owner: &WorkerOwner) {
    let region = pools();
    let config = DeckMixerConfig::builder().eq_bands(4).build();
    let prep = kithara_play::ResourcePrep::builder()
        .worker(kithara_play::PlayWorker::new(
            kithara_play::PlayWorkerConfig::builder(region.clone())
                .worker(worker_owner.0.clone())
                .build(),
        ))
        .build();
    let mut queue = Queue::new(QueueConfig::builder().prep(prep).mixer(config).build());
    let shape = StreamShape::new(NonZeroU32::new(128).expect("block size"), mock::SAMPLE_RATE);
    let mut mixer = mock::MixerRig::new(config, shape, &region).expect("real EQ mixer");
    let mut loads = mock::DeckRig::new(config).expect("dispatcher");
    let eq = queue.control();
    let handle = eq.clone();
    mixer_call(&mut queue, &mut mixer, &mut loads, eq.clone(), |control| {
        control.set_eq_layout(
            [(250.0, 0.0), (1_000.0, 0.0), (4_000.0, 0.0)]
                .map(|(frequency, gain)| {
                    EqBandConfig::builder()
                        .frequency(frequency)
                        .gain_db(gain.into())
                        .build()
                })
                .to_vec(),
        )
    });
    mixer_call(&mut queue, &mut mixer, &mut loads, eq.clone(), |control| {
        control.set_eq_gain(1, 4.0)
    });
    assert_eq!(
        (0..handle.eq_band_count())
            .map(|band| handle.eq_gain(band).expect("band"))
            .collect::<Vec<_>>(),
        vec![0.0, 4.0, 0.0]
    );
    let rendered = mixer.ends.snapshot.read();
    assert_eq!(
        (0..rendered.eq.bands())
            .map(|band| f32::from(rendered.eq.gain(band).expect("band")))
            .collect::<Vec<_>>(),
        vec![0.0, 4.0, 0.0]
    );
    mixer_call(&mut queue, &mut mixer, &mut loads, eq.clone(), |control| {
        control.set_eq_layout(
            [(100.0, -6.0), (500.0, -2.0), (2_000.0, 2.0), (8_000.0, 5.0)]
                .map(|(frequency, gain)| {
                    EqBandConfig::builder()
                        .frequency(frequency)
                        .gain_db(gain.into())
                        .build()
                })
                .to_vec(),
        )
    });
    assert_eq!(handle.eq_band_count(), 4);
    assert_eq!(handle.eq_gain(2), Some(2.0));
    mixer_call(&mut queue, &mut mixer, &mut loads, handle, |control| {
        control.set_eq_gain(3, 1.0)
    });
    assert_eq!(
        (0..eq.eq_band_count())
            .map(|band| eq.eq_gain(band).expect("band"))
            .collect::<Vec<_>>(),
        vec![-6.0, -2.0, 2.0, 1.0]
    );
    let rendered = mixer.ends.snapshot.read();
    assert_eq!(
        (0..rendered.eq.bands())
            .map(|band| f32::from(rendered.eq.gain(band).expect("band")))
            .collect::<Vec<_>>(),
        vec![-6.0, -2.0, 2.0, 1.0]
    );
    mixer_call(&mut queue, &mut mixer, &mut loads, eq, |control| {
        control.set_eq_layout(vec![EqBandConfig::builder().gain_db((-9.0).into()).build()])?;
        control.reset_eq()
    });
    let rendered = mixer.ends.snapshot.read();
    assert_eq!(rendered.eq.bands(), 1);
    assert_eq!(rendered.eq.gain(0), Some(kithara_play::GainDb::DEFAULT));
    assert_eq!(rendered.eq.killed(0), Some(false));
}

#[kithara::test(tokio)]
#[case(f64::INFINITY, Some(Duration::from_secs(10)), 441_000)]
#[case(f64::INFINITY, None, 0)]
#[case(f64::NAN, Some(Duration::from_secs(10)), 0)]
async fn seek_frame_index_clamps_unrepresentable_targets(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] target: f64,
    #[case] duration: Option<Duration>,
    #[case] expected_frame: u64,
) {
    let (mut queue, _, _, mut rig, fixture_directory) = pending_selection(&worker_owner.0);
    let seq = queue
        .active
        .iter()
        .find_map(|active| active.load)
        .expect("selected load")
        .seq();
    let (loaded, source_packets) = crate::mock::synthetic_request(
        &queue,
        &mut rig,
        seq,
        kithara_signal::AudioChunkInfo {
            media_end: duration,
            ..crate::mock::fixture_chunk()
        },
    );
    answer_loaded(&mut queue, &mut rig, loaded);
    finish(&mut queue, &mut rig);
    let control = queue.control();
    assert_eq!(
        control.duration_seconds(),
        duration.map(|duration| duration.as_secs_f64())
    );
    let result = drive_call(
        &mut queue,
        control.clone(),
        move |control| control.seek(target),
        |queue| {
            state::tests::with_outbox(queue, &mut rig, |queue, pass, out| {
                HostedDeck::drain(queue, pass, out);
            });
        },
    );
    assert!(
        result.is_ok(),
        "unrepresentable seek must clamp successfully: {result:?}"
    );
    let position = control.position_seconds().expect("clamped position");
    assert_eq!(
        (position * 44_100.0)
            .round()
            .to_u64()
            .expect("clamped position frames fit u64"),
        expected_frame
    );
    drop(source_packets);
    drop((queue, rig));
    fixture_directory.finish().await;
}

/// Appends `next` to `queue`, selects it and returns where its lane starts.
fn append_and_select(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    dir: &crate::mock::QueueFixture,
) -> kithara_render::LaneStart {
    let next = TrackId::allocate();
    with_outbox(queue, rig, |queue, out| {
        Player::apply(
            queue,
            QueueCommand::Append {
                position: Position::ZERO,
                id: next,
                source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            },
            out,
        )?;
        Player::apply(
            queue,
            QueueCommand::Select {
                id: next,
                transition: Transition::None,
            },
            out,
        )
    })
    .expect("append and select the next track");
    requested_load(rig, load_seq(queue, next)).start
}

#[kithara::test(tokio)]
async fn keylock_toggled_on_a_playing_queue_reads_back_and_reaches_a_track_appended_after_it(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, _, _, mut rig, dir) = selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let control = queue.control();
    assert_eq!(
        control.warp_controls().map(|controls| controls.pitch()),
        Some(Pitch::default()),
        "the queue starts with keylock off"
    );

    drive_call(
        &mut queue,
        control.clone(),
        |control| control.step_pitch(PitchStep::ToggleKeylock),
        |queue| {
            state::tests::with_outbox(queue, &mut rig, |queue, pass, out| {
                HostedDeck::drain(queue, pass, out);
            });
        },
    )
    .expect("keylock accepted");
    let held = Pitch::HELD;
    assert_eq!(
        control.warp_controls().map(|controls| controls.pitch()),
        Some(held),
        "the step reads back once accepted"
    );

    let start = append_and_select(&mut queue, &mut rig, &dir);
    assert_eq!(
        start.controls.pitch(),
        held,
        "the next track starts with keylock"
    );
    drop((queue, rig));
    dir.finish().await;
}

/// Two steps in one pass both count: the deck reads back two semitones up
/// and a track appended afterwards starts there.
#[kithara::test(tokio)]
async fn two_pitch_steps_in_one_pass_read_back_and_reach_a_track_appended_after_them(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, _, _, mut rig, dir) = selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let control = queue.control();

    with_outbox(&mut queue, &mut rig, |queue, out| {
        for _ in 0..2 {
            Player::apply(queue, QueueCommand::StepPitch(PitchStep::Up), out)?;
        }
        Ok::<(), PlayError>(())
    })
    .expect("both steps accepted");
    queue.publish();
    let raised = Pitch::Vinyl {
        shift: Semitones::checked(2).expect("fixture shift is in range"),
    };
    assert_eq!(
        control.warp_controls().map(|controls| controls.pitch()),
        Some(raised),
        "both steps read back"
    );

    let start = append_and_select(&mut queue, &mut rig, &dir);
    assert_eq!(
        start.controls.pitch(),
        raised,
        "the next track starts at the deck's pitch: {start:?}"
    );
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(native)]
fn grouped_mix_is_observed_after_the_deck_receipt(#[by_ref] worker_owner: &WorkerOwner) {
    let region = pools();
    let config = DeckMixerConfig::default();
    let prep = kithara_play::ResourcePrep::builder()
        .worker(kithara_play::PlayWorker::new(
            kithara_play::PlayWorkerConfig::builder(region.clone())
                .worker(worker_owner.0.clone())
                .build(),
        ))
        .build();
    let mut queue = Queue::new(QueueConfig::builder().prep(prep).mixer(config).build());
    let shape = StreamShape::new(NonZeroU32::new(128).expect("block size"), mock::SAMPLE_RATE);
    let mut mixer = mock::MixerRig::new(config, shape, &region).expect("mixer");
    let mut loads = mock::DeckRig::new(config).expect("dispatcher");
    let control = queue.control();
    mixer_call(
        &mut queue,
        &mut mixer,
        &mut loads,
        control.clone(),
        |control| {
            control
                .mix(When::Next, DeckMixSettingsChange::Muted(true))
                .map(drop)
        },
    );
    assert!(control.mix_settings().muted());
    assert_eq!(
        control.mix_settings(),
        DeckMixSettings::builder().muted(true).build()
    );
}

#[kithara::test(tokio)]
async fn grouped_track_changes_are_read_whole_and_refused_before_broadcast(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, _, _, mut rig, dir) = selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let control = queue.control();
    drive_call(
        &mut queue,
        control.clone(),
        |control| control.configure_track(WarpControlsChange::Pitch(Pitch::HELD).into()),
        |queue| {
            state::tests::with_outbox(queue, &mut rig, |queue, pass, out| {
                HostedDeck::drain(queue, pass, out);
            });
        },
    )
    .expect("owner change accepted");
    let initial = control.track_settings();
    assert_eq!(initial.controls().pitch(), Pitch::HELD);
    let result = drive_call(
        &mut queue,
        control.clone(),
        |control| control.configure_track(TrackSettingsChange::Speed(f32::NAN)),
        |queue| {
            state::tests::with_outbox(queue, &mut rig, |queue, pass, out| {
                HostedDeck::drain(queue, pass, out);
            });
        },
    );
    assert!(matches!(
        result,
        Err(QueueError::Play(PlayError::InvalidParameter { .. }))
    ));
    assert_eq!(control.track_settings(), initial);
    let start = append_and_select(&mut queue, &mut rig, &dir);
    assert_eq!(start.controls, initial.controls());
    drop((queue, rig));
    dir.finish().await;
}
