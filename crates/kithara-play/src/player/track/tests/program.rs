use std::num::{NonZeroU64, NonZeroUsize};

use super::*;
use crate::Bound;

fn apply_lane(track: &mut Track, inbox: &mut Inbox<LaneProtocol>) {
    let segment = track.segment.id;
    inbox.drain();
    while let Some(due) = inbox.next_due(LaneFrame { segment, frame: 0 }, 8_192) {
        due.apply(lane_applied(None, Some(segment)));
    }
    track.settle_lane();
    while track.lane_receipt().is_some() {}
}

fn play_loaded(track: &mut Track, rig: &mut Rig) {
    command_at_zero(
        track,
        rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    )
    .expect("native Start");
    let mut started = rig.block(frame(0), 0.0);
    settle(track, rig, &mut started);
}

#[kithara::test]
fn a_seek_overtakes_stale_preparation_of_the_previous_segment() {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seek {
            to: Duration::from_secs(2),
        },
    )
    .expect("first seek admitted");
    let old = track.segment.id;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seek {
            to: Duration::from_secs(4),
        },
    )
    .expect("later seek admitted");
    let current = track.segment.id;
    assert_ne!(old, current);
    assert!(!track.segment.ready);
    let bound = Bound::AtOrAfter(frame(128));
    assert_eq!(track_entry(&track, &mut rig, bound), None);
    inbox.drain();
    inbox
        .next_due(
            LaneFrame {
                segment: old,
                frame: 0,
            },
            1,
        )
        .expect("stale preparation")
        .apply(lane_applied(None, Some(old)));
    assert!(
        !in_pass(&mut rig, frame(0), |out| track.prepare_entry(frame(128), out))
            .expect("old receipt intake")
    );
    assert!(!track.segment.ready);
    assert_eq!(track.segment.id, current);
    assert_eq!(track_entry(&track, &mut rig, bound), None);
    inbox
        .next_due(
            LaneFrame {
                segment: current,
                frame: 0,
            },
            1,
        )
        .expect("current preparation")
        .apply(lane_applied(None, Some(current)));
    assert!(
        in_pass(&mut rig, frame(0), |out| track.prepare_entry(frame(128), out))
            .expect("current receipt intake")
    );
    assert!(track.segment.ready);
    assert_eq!(track_entry(&track, &mut rig, bound), Some(frame(128)));
}

#[kithara::test]
async fn pause_and_resume_keep_the_consumed_mark() {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "pause-consumed").await;
    play_loaded(&mut track, &mut rig);
    let pause = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Pause {
                at: When::At(frame(128)),
            },
            out,
        )
    })
    .expect("live scope")
    .expect("native Stop");
    let mut stopped = rig.block(frame(128), 1.5);
    let mark = stopped
        .iter()
        .find(|receipt| receipt.seq == pause)
        .expect("Stop owner receipt")
        .batch
        .commands
        .iter()
        .find_map(|part| match part {
            DeckPart::Returned(Returned::Stopped {
                slot: A,
                resume: Some(mark),
            }) => Some(*mark),
            _ => None,
        })
        .expect("consumed resume mark");
    settle(&mut track, &mut rig, &mut stopped);
    assert_eq!(track.resume, Some(mark));
    assert_eq!(track.snapshot().position, Position::from_secs_f64(1.5));
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("paused speed");
    in_pass(&mut rig, frame(128), |out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(frame(256)),
            },
            out,
        )
    })
    .expect("live scope")
    .expect("resume");
    inbox.drain();
    let mut commands = Vec::new();
    while let Some(due) = inbox.next_due(
        LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        1,
    ) {
        commands.extend(due.commands().iter().cloned());
        due.apply(lane_applied(None, Some(track.segment.id)));
    }
    assert!(
        commands.iter().any(|command| matches!(
            command,
            LaneCommand::Segment { from, .. } if *from == mark.position
        )),
        "resume rebuilds from the consumed mark"
    );
}

#[kithara::test]
fn a_finite_endpoint_uses_the_accepted_program() {
    let (track, rate) = projecting_track();
    assert_eq!(
        track.planned_end(rate).expect("planned EOF"),
        Some(frame(10))
    );
}

#[kithara::test]
async fn one_track_seeks_without_rewinding_the_other_voice() {
    let mut rig = rig();
    let (mut leading, _) = loaded(&mut rig, A, "seek-leading").await;
    let (mut following, _) = loaded(&mut rig, B, "seek-following").await;
    play_loaded(&mut leading, &mut rig);
    play_loaded(&mut following, &mut rig);
    let other = following.snapshot();
    let leading_id = leading.item;
    command_at_zero(
        &mut leading,
        &mut rig,
        TrackCommand::Seek {
            to: Duration::from_secs(3),
        },
    )
    .expect("leading seek");
    assert_eq!(leading.item, leading_id);
    assert_eq!(following.snapshot().position, other.position);
    assert_eq!(following.snapshot().status, other.status);
    assert_eq!(following.segment.id, SegmentId::FIRST);
    assert_eq!(following.mark, other.mark);
}

#[kithara::test]
async fn a_paused_seek_keeps_the_transport_stopped() {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "paused-seek").await;
    play_loaded(&mut track, &mut rig);
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(128)),
        },
    )
    .expect("native Stop");
    let mut stopped = rig.block(frame(128), 1.5);
    settle(&mut track, &mut rig, &mut stopped);
    assert!(matches!(
        track.snapshot().status,
        TrackStatus::Paused { .. }
    ));
    let target = Duration::from_secs(4);
    command_at_zero(&mut track, &mut rig, TrackCommand::Seek { to: target })
        .expect("paused seek");
    assert!(matches!(
        track.snapshot().status,
        TrackStatus::Paused { .. }
    ));
    assert!(track.play.is_none());
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            1,
        )
        .expect("paused seek segment");
    assert!(matches!(
        due.commands(),
        [LaneCommand::Segment { from, .. }] if *from == target
    ));
}

#[kithara::test]
fn a_seek_keeps_the_requested_source_target() {
    let (mut track, mut inbox) = prepared_track();
    track.extent.media_origin = Some(Duration::from_millis(576));
    let target = Duration::from_secs(2);
    let mut rig = rig();
    command_at_zero(&mut track, &mut rig, TrackCommand::Seek { to: target })
        .expect("source-preserving seek");
    assert!(matches!(
        lane_commands(&mut inbox).as_slice(),
        [LaneCommand::Segment { from, .. }] if *from == Duration::from_millis(2_576)
    ));
}

#[kithara::test]
async fn retired_speed_survives_seek_with_a_future_session_fade() {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "seek-retired-speed").await;
    play_loaded(&mut track, &mut rig);
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("manual speed");
    apply_lane(&mut track, &mut inbox);
    assert_eq!(track.settings.config().speed(), 1.25);
    assert!(track.lane_receipt().is_none());
    let fade_at = frame(512);
    let faded = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Fade {
                at: When::At(fade_at),
                envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                dir: FadeDir::In,
            },
            out,
        )
    })
    .expect("live scope")
    .expect("future fade");
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seek {
            to: Duration::from_secs(2),
        },
    )
    .expect("seek after retired speed");
    assert_eq!(track.settings.config().speed(), 1.25);
    assert_eq!(track.projected().speed(), 1.25);
    assert!(
        track
            .playback_commands
            .iter()
            .any(|operation| operation.seq == Some(faded)),
        "the future fade stays on its session frame"
    );
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            1,
        )
        .expect("seek segment");
    assert!(matches!(
        due.commands(),
        [LaneCommand::Segment {
            speed: SpeedCurve::Constant(speed),
            from,
            ..
        }] if *speed == 1.25 && *from == Duration::from_secs(2)
    ));
}

#[kithara::test]
fn an_ongoing_ramp_keeps_its_unfinished_phase_across_seek() {
    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let mut rig = rig();
    let frames = NonZeroU64::new(40).expect("ramp frames");
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Ramp { to: 2.0, frames },
            at: When::Next,
        },
    )
    .expect("accepted ramp");
    apply_lane(&mut track, &mut inbox);
    track.mark = Some(SlotMark {
        session: frame(10),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 10,
        },
        position: Duration::from_millis(10),
    });
    retain_projection_source(&mut track, mock::SAMPLE_RATE);
    assert!(matches!(
        track.continued_speed().expect("remaining ramp"),
        SpeedCurve::Ramp { to, frames } if to == 2.0 && frames.get() == 30
    ));
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seek {
            to: Duration::from_secs(1),
        },
    )
    .expect("seek during ramp");
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            1,
        )
        .expect("seek segment");
    assert!(
        due.commands().iter().any(|command| matches!(
            command,
            LaneCommand::Segment {
                speed: SpeedCurve::Ramp { to, frames },
                ..
            } if *to == 2.0 && frames.get() == 30
        )),
        "{:?}",
        due.commands()
    );
}

#[kithara::test]
async fn a_failed_seek_keeps_the_previous_anchor_and_future_fade() {
    let mut rig = rig();
    let (mut track, _) = loaded(&mut rig, A, "failed-seek").await;
    play_loaded(&mut track, &mut rig);
    let fade_at = frame(512);
    let faded = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Fade {
                at: When::At(fade_at),
                envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                dir: FadeDir::In,
            },
            out,
        )
    })
    .expect("live scope")
    .expect("future fade");
    let (sender, _inbox) = channel(
        ChannelConfig::builder()
            .capacity(NonZeroUsize::new(1).expect("one batch"))
            .targets(1)
            .build(),
    );
    replace_lane_sender(&mut track.lane, sender);
    track
        .send_lane(LaneCommand::SetSpeed(SpeedCurve::Constant(1.1)), When::Next)
        .expect("occupy the lane");
    let before = track.snapshot();
    let segment = track.segment.id;
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| track.apply(
            TrackCommand::Seek {
                to: Duration::from_secs(3),
            },
            out
        )),
        Err(PlayError::Full("lane"))
    ));
    assert_eq!(track.segment.id, segment);
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().status, before.status);
    assert!(
        track
            .playback_commands
            .iter()
            .any(|operation| operation.seq == Some(faded))
    );
}

#[kithara::test]
fn compaction_keeps_an_unfinished_ramp_beside_prepared_pcm() {
    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let mut rig = rig();
    let frames = NonZeroU64::new(40).expect("ramp frames");
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Ramp { to: 2.0, frames },
            at: When::Next,
        },
    )
    .expect("accepted ramp");
    apply_lane(&mut track, &mut inbox);
    track.mark = Some(SlotMark {
        session: frame(10),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 10,
        },
        position: Duration::from_millis(10),
    });
    retain_projection_source(&mut track, mock::SAMPLE_RATE);
    let prepared = track
        .observed_source
        .expect("prepared PCM of the old section");
    let before = track.lane_commands.operations().len();
    track
        .lane_commands
        .fold_superseded_speeds(track.segment.id, 10);
    assert_eq!(track.lane_commands.operations().len(), before);
    assert!(track.lane_commands.operations().iter().any(|operation| {
        matches!(
            operation.command,
            LaneCommand::SetSpeed(SpeedCurve::Ramp { .. })
        )
    }));
    assert_eq!(track.observed_source, Some(prepared));
    assert!(track.lane_receipt().is_none());
    assert!(matches!(
        track.continued_speed().expect("remaining ramp after fold"),
        SpeedCurve::Ramp { to, frames } if to == 2.0 && frames.get() == 30
    ));
}

#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
#[kithara::test]
#[kithara::hang_watchdog]
fn key_locked_tempo_change_keeps_source_pitch_on_the_real_renderer() {
    const SAMPLE_RATE: u32 = 8_000;
    const CAPTURE_FRAMES: usize = 2_000;
    const WARMUP_FRAMES: usize = 4_096;
    const TONE_FRAMES: usize = 65_536;

    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(
            TrackSettingsChange::Controls(kithara_warp::WarpControlsChange::Pitch(Pitch::HELD)),
            When::Next,
        ),
    )
    .expect("key lock");
    apply_lane(&mut track, &mut inbox);
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(TrackSettingsChange::Speed(0.8), When::Next),
    )
    .expect("tempo change");
    apply_lane(&mut track, &mut inbox);
    assert!(track.settings.config().controls().pitch().keylock());
    assert_eq!(track.projected().speed(), 0.8);

    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let spec = AudioSpec::stereo(rate);
    let backend = *StretchKind::all()
        .iter()
        .find(|backend| {
            backend
                .capabilities()
                .contains(kithara_warp::WarpCapabilities::KEYLOCK)
        })
        .expect("a key-lock backend is enabled");
    let tone: Vec<f32> = (0..TONE_FRAMES)
        .flat_map(|frame| {
            let phase = frame.to_f32().expect("frame") * std::f32::consts::TAU * 440.0
                / SAMPLE_RATE.to_f32().expect("rate");
            let sample = phase.sin() * 0.5;
            [sample, sample]
        })
        .collect();
    let render = |speed: f32| {
        let config = kithara_warp::WarpConfig::builder()
            .backend(backend)
            .speed(speed)
            .controls(
                kithara_warp::WarpControls::builder()
                    .pitch(Pitch::HELD)
                    .build(),
            )
            .render_quantum_frames(NonZeroUsize::new(128).expect("quantum"))
            .build();
        let pools = pools();
        let mut renderer = kithara_warp::Warp::new((), &config).renderer(spec, pools.clone());
        renderer.prepare_engine_latency(spec).expect("service");
        let mut source = 0_u64;
        let mut capture = Vec::new();
        while capture.len() < WARMUP_FRAMES + CAPTURE_FRAMES {
            hang_tick!();
            renderer.prepare_engine_latency(spec).expect("service");
            let remaining = TONE_FRAMES.saturating_sub(usize::try_from(source).expect("source"));
            let frames = renderer
                .prepare_source_window(
                    AudioChunkInfo {
                        spec,
                        frame_offset: source,
                        ..Default::default()
                    },
                    remaining,
                    128,
                )
                .expect("source quantum")
                .get();
            let start = usize::try_from(source).expect("source frame") * 2;
            assert!(start + frames * 2 <= tone.len());
            let samples = &tone[start..start + frames * 2];
            let output = renderer
                .render_quantum(kithara_signal::AudioChunk::new(
                    AudioChunkInfo {
                        spec,
                        frame_offset: source,
                        frames: u32::try_from(frames).expect("frames"),
                        ..Default::default()
                    },
                    kithara_test_utils::bufpool::sample_buffer(&pools, samples),
                ))
                .continue_value()
                .expect("prepared shape")
                .expect("continuous audio");
            capture.extend(output.samples.as_chunks::<2>().0.iter().map(|pair| pair[0]));
            source += u64::try_from(frames).expect("source frames");
            hang_reset!();
        }
        (source, capture)
    };
    let (slow_source, slow) = render(track.projected().speed());
    let (unity_source, unity) = render(1.0);
    assert!(
        slow_source < unity_source,
        "key-locked tempo changes the source consumption"
    );
    for capture in [&slow, &unity] {
        let capture = &capture[WARMUP_FRAMES..WARMUP_FRAMES + CAPTURE_FRAMES];
        let mut sine = 0.0;
        let mut cosine = 0.0;
        let mut energy = 0.0;
        for (frame, sample) in capture.iter().enumerate() {
            let phase = frame.to_f64().expect("frame") * std::f64::consts::TAU * 440.0
                / f64::from(SAMPLE_RATE);
            sine += f64::from(*sample) * phase.sin();
            cosine += f64::from(*sample) * phase.cos();
            energy += f64::from(*sample).powi(2);
        }
        let count = capture.len().to_f64().expect("sample count");
        let amplitude = 2.0 * sine.hypot(cosine) / count;
        let residual = (1.0 - 2.0 * (sine * sine + cosine * cosine) / count / energy)
            .max(0.0)
            .sqrt();
        assert!((0.47..=0.51).contains(&amplitude), "amplitude={amplitude}");
        assert!(residual <= 0.01, "440 Hz residual={residual}");
    }
}
