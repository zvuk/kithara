use kithara_config::ConfigOwner;
use kithara_stream::PlayheadRead;
use kithara_warp::WarpControlsChange;

use super::{
    A, AudioChunkInfo, AudioSpec, DeckMixSettings, DeckPart, DeckRig, Dispatched,
    DispatcherCommand, Duration, FrameCount, Inbox, LaneCommand, LaneFrame, LaneProtocol,
    NonZeroU32, OpenedTrack, Outbox, Outcome, Pitch, PlayError, Player, Position, Rejection,
    Returned, Seat, SegmentId, Seq, Settled, SlotMark, SlotSnapshot, SlotState, SpeedCurve,
    TestPools, Track, TrackCommand, TrackReceipt, TrackSettingsChange, TrackStatus, When,
    arm_playing, command_at_zero, frame, in_deck_pass, in_pass, kithara, lane_applied,
    lane_commands, load, loaded, mock, playing_mark, playing_prepared, pools, prepared_track, rig,
    seated, settle, track,
};
#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
use super::{Arc, StretchKind, core};
use crate::player::Track as _;

#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
fn curve_source(
    inbox: Inbox<LaneProtocol>,
    rate: NonZeroU32,
    origin: u64,
    quantum: std::num::NonZeroUsize,
) -> kithara_render::WarpSource<kithara_render::mock::ScriptedSource, TestPools> {
    let pools = pools();
    let spec = AudioSpec::stereo(rate);
    let resume = spec
        .duration_for(origin + 600)
        .expect("consumed source boundary");
    let prefix = u64::try_from(spec.frames_for(resume).expect("native render prefix").get())
        .expect("native prefix frame fits u64");
    let chunks = [origin, prefix].map(|start| {
        kithara_audio::TrackStep::Produced(kithara_audio::Fetch::data(
            kithara_signal::AudioChunk::new(
                AudioChunkInfo {
                    spec,
                    frames: 8_192,
                    frame_offset: start,
                    timestamp: spec.duration_for(start).expect("source frame"),
                    end_timestamp: spec.duration_for(start + 8_192).expect("source end"),
                    source_span: kithara_signal::SourceSpan::new(
                        start,
                        start + 8_192,
                        spec.sample_rate,
                        8_192,
                    ),
                    visible_origin: Some(Duration::ZERO),
                    media_origin: Some(Duration::ZERO),
                    ..AudioChunkInfo::default()
                },
                kithara_test_utils::bufpool::sample_buffer(&pools, &[0.25; 16_384]),
            ),
        ))
    });
    let backend = *StretchKind::all()
        .iter()
        .find(|backend| {
            backend
                .capabilities()
                .contains(kithara_warp::WarpCapabilities::RATE)
        })
        .expect("a rate backend is enabled");
    let warp = kithara_warp::Warp::new(
        (),
        &kithara_warp::WarpConfig::builder()
            .backend(backend)
            .render_quantum_frames(quantum)
            .build(),
    );
    kithara_render::WarpSource::new(
        kithara_render::mock::ScriptedSource::new(chunks),
        warp.renderer(spec, pools.clone()),
        spec,
        pools,
        kithara_render::LaneSetup {
            inbox,
            preload_chunks: std::num::NonZeroUsize::MIN,
            declick: kithara_dsp::param::SmootherConfig::default(),
        },
    )
}

#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
#[kithara::hang_watchdog]
fn next_curve_chunk<T: kithara_audio::AudioSource<Chunk = kithara_signal::AudioChunk>>(
    source: &mut kithara_render::WarpSource<T, TestPools>,
) -> kithara_signal::AudioChunk {
    use kithara_audio::AudioSource;
    loop {
        hang_tick!();
        let _ = source.prepare_deferred();
        source.finish_deferred();
        match source.step_track() {
            kithara_audio::TrackStep::Produced(kithara_audio::Fetch::Data { data, .. }) => {
                source.admitted();
                hang_reset!();
                return data;
            }
            kithara_audio::TrackStep::StateChanged | kithara_audio::TrackStep::Blocked(_) => {}
            _ => panic!("the prepared curve source must produce PCM"),
        }
    }
}

#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
pub(super) fn assert_quiet_curve_source_span_projection() {
    let frames = std::num::NonZeroU64::new(1_920).expect("curve frames");
    let curves = [
        SpeedCurve::Constant(1.0),
        SpeedCurve::Constant(0.5),
        SpeedCurve::Constant(1.5),
        SpeedCurve::Constant(1.1),
        SpeedCurve::Ramp { frames, to: 2.0 },
        SpeedCurve::Steps(Arc::from([(960, 2.0)])),
        SpeedCurve::Steps(Arc::from([(0, 1.25), (960, 2.0)])),
        SpeedCurve::Approach(
            kithara_signal::ExponentialApproach::new(1.25, 2.0, 480.0).expect("explicit origin"),
        ),
        SpeedCurve::ApproachSteps(Arc::from([
            (
                0,
                kithara_signal::ExponentialApproach::new(1.25, 2.0, 480.0).expect("first law"),
            ),
            (
                700,
                kithara_signal::ExponentialApproach::new(1.8, 0.75, 220.5).expect("second law"),
            ),
        ])),
    ];
    for rate in [44_100, 48_000] {
        let rate = NonZeroU32::new(rate).expect("native rate");
        for origin in [0, 1] {
            for quantum in [40, 120] {
                let quantum = std::num::NonZeroUsize::new(quantum).expect("quantum");
                for curve in &curves {
                    assert_quiet_curve_projection(curve, frames, rate, origin, quantum);
                }
            }
        }
    }
}

#[cfg(any(
    feature = "stretch-glide",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
#[kithara::hang_watchdog]
fn assert_quiet_curve_projection(
    curve: &SpeedCurve,
    frames: std::num::NonZeroU64,
    rate: NonZeroU32,
    origin: u64,
    quantum: std::num::NonZeroUsize,
) {
    let mut rig = rig();
    let (mut track, inbox) = prepared_track();
    let mut source = curve_source(inbox, rate, origin, quantum);
    track.status = TrackStatus::Playing { since: frame(0) };
    let predecessor = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Ramp { frames, to: 3.0 },
            at: When::Next,
        },
    )
    .expect("native in-segment speed");
    let mut consumed = None;
    while source.cursor().frame < 1_920 {
        hang_tick!();
        let chunk = next_curve_chunk(&mut source);
        if track.source_basis.is_none() {
            track.source_basis = Some(chunk.meta);
        }
        let end = chunk.meta.lane_frame + u64::from(chunk.meta.frames);
        if end == 480 {
            consumed = Some(SlotMark {
                session: frame(480),
                lane: LaneFrame {
                    segment: chunk.meta.segment,
                    frame: end,
                },
                position: chunk
                    .meta
                    .source_span
                    .expect("native predecessor span")
                    .position_at(u64::from(chunk.meta.frames))
                    .expect("consumed endpoint"),
            });
        }
    }
    rig.with_outbox(|out| track.tick(frame(480), out))
        .expect("native predecessor receipt");
    let consumed = consumed.expect("a consumed predecessor quantum");
    let spec = AudioSpec::stereo(rate);
    assert_eq!(
        consumed.position,
        spec.duration_for(origin + 600)
            .expect("native consumed mark")
    );
    assert_eq!(source.cursor().frame, 1_920);
    assert_eq!(track.snapshot().speed, 3.0);
    track.mark = Some(consumed);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq, at })
            if seq == predecessor && at == (LaneFrame { segment: consumed.lane.segment, frame: 0 }))
    );
    assert!(track.lane_receipt().is_none());
    assert!(track.lane_commands.receipts.is_empty());
    track.status = TrackStatus::Paused {
        at: consumed.position,
    };
    track.resume = Some(consumed);
    track.mark = Some(consumed);
    let available = track.lane.sender().expect("real lane").available();
    let issued_at = source.cursor();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: curve.clone(),
            at: When::Next,
        },
    );
    let segment = track.segment.id;
    let seq = track
        .lane_commands
        .operations()
        .last()
        .expect("native Segment")
        .seq;
    assert_eq!(
        track.lane.sender().expect("real lane").available() + 1,
        available
    );
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .rev()
            .take_while(|operation| operation.seq == seq)
            .all(|operation| !operation.applied)
    );
    assert!(!track.segment.ready);
    let mut spans = Vec::new();
    let mut metadata = Vec::new();
    let endpoint = origin + 3_960;
    while source.cursor().segment != segment
        || metadata.last().is_none_or(|meta: &AudioChunkInfo| {
            meta.source_span
                .and_then(|span| span.source_ratio_at(span.output_frames()))
                .is_none_or(|(numerator, denominator)| {
                    numerator / denominator < u128::from(endpoint)
                })
        })
    {
        hang_tick!();
        let chunk = next_curve_chunk(&mut source);
        metadata.push(chunk.meta);

        assert_eq!(chunk.meta.segment, segment);
        spans.push((
            chunk.meta.lane_frame,
            chunk.meta.source_span.expect("actual rendered source law"),
        ));
    }
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("real segment readiness");
    assert!(track.segment.ready);
    assert_eq!(track.segment.id, segment);
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .filter(|operation| operation.seq == seq)
            .all(|operation| operation.applied)
    );
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: answered, at }) if answered == seq && at == issued_at)
    );
    assert!(track.lane_receipt().is_none());
    track.observed_source = metadata.first().copied();
    let initial = spans
        .first()
        .expect("first new quantum")
        .1
        .position_at(0)
        .expect("physical initial anchor");
    assert_eq!(initial, consumed.position);
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(playing_mark(segment, initial));
    track.extent.duration = Some(spec.duration_for(endpoint).expect("native endpoint"));
    let mut physical_end = None;
    for (start, span) in spans {
        for offset in 0..=span.output_frames() {
            let actual = span.position_at(offset).expect("actual source coordinate");
            let at = start + offset;
            let planned = track
                .planned(frame(i64::try_from(at).expect("session frame")), rate)
                .expect("Player projection")
                .0;
            assert!(
                planned.abs_diff(actual) <= Duration::from_nanos(1),
                "{curve:?} at {at}: planned {planned:?}, source {actual:?}"
            );
            let (numerator, denominator) = span
                .source_ratio_at(offset)
                .expect("exact physical boundary");
            if physical_end.is_none() && numerator / denominator >= u128::from(endpoint) {
                physical_end = Some(frame(i64::try_from(at).expect("physical end")));
            }
        }
    }
    assert_eq!(
        track.planned_end(rate).expect("physical end projection"),
        physical_end,
        "{curve:?}"
    );
    for meta in metadata {
        let span = meta.source_span.expect("observed source geometry");
        for offset in [0, 1, u64::from(meta.frames) / 2, u64::from(meta.frames)] {
            let at = meta.lane_frame + offset;
            if at
                >= u64::try_from(i64::from(physical_end.expect("physical EOF")))
                    .expect("positive EOF")
            {
                continue;
            }
            track.observed_source = Some(meta);
            track.mark = Some(SlotMark {
                session: frame(i64::try_from(at).expect("session mark")),
                lane: LaneFrame { segment, frame: at },
                position: span.position_at(offset).expect("exact consumed position"),
            });
            assert_eq!(
                track.planned_end(rate).expect("interior physical EOF"),
                physical_end,
                "{curve:?}, rate {rate}, source origin {origin}, quantum {quantum}, consumed {at}"
            );
        }
    }
}

#[kithara::test]
#[case::seek(false)]
#[case::cue(true)]
fn public_media_target_is_translated_once_before_the_raw_segment(#[case] cue: bool) {
    let (mut track, mut inbox) = prepared_track();
    track.extent.media_origin = Some(Duration::from_millis(576));
    let target = Position::from_secs(2);
    let mut rig = rig();
    in_pass(&mut rig, frame(0), |out| {
        if cue {
            track.cue(target, SpeedCurve::Constant(1.25), out)
        } else {
            track.apply(TrackCommand::Seek { to: target }, out)
        }
    })
    .expect("known media target");
    let commands = lane_commands(&mut inbox);
    assert!(matches!(
        commands.as_slice(),
        [LaneCommand::Segment { from, .. }] if *from == Duration::from_millis(2_576)
    ));
}

#[kithara::test]
#[case::jump(false)]
#[case::align(true)]
fn timed_media_target_is_translated_once_before_the_raw_lane_batch(#[case] align: bool) {
    let (mut track, mut inbox) = playing_prepared(Duration::from_millis(576));
    track.extent.media_origin = Some(Duration::from_millis(576));
    let mut rig = rig();
    let target = Position::from_secs(2);
    let at = frame(8_000);
    let command = if align {
        TrackCommand::Align {
            to: target,
            speed: SpeedCurve::Constant(1.25),
            at,
        }
    } else {
        TrackCommand::Jump { to: target, at }
    };
    in_pass(&mut rig, frame(0), |out| track.apply(command, out)).expect("known timed media target");
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 8_000,
            },
            1,
        )
        .expect("raw lane batch");
    assert!(due.commands().iter().any(|command| {
        matches!(command, LaneCommand::Jump { to } if *to == Duration::from_millis(2_576))
    }));
    due.apply(lane_applied(None, None));
}

#[kithara::test]
#[case::seek(0)]
#[case::jump(1)]
#[case::align(2)]
#[case::cue(3)]
fn unknown_media_translation_refuses_commands_without_changing_the_snapshot(#[case] command: u8) {
    let (mut track, mut inbox) = prepared_track();
    track.extent.media_origin = None;
    track.position = Position::from_secs(7);
    let before = track.snapshot();
    let mut rig = rig();
    let target = Position::from_secs(2);
    let result = in_pass(&mut rig, frame(0), |out| match command {
        0 => track.apply(TrackCommand::Seek { to: target }, out),
        1 => track.apply(
            TrackCommand::Jump {
                to: target,
                at: frame(8_000),
            },
            out,
        ),
        2 => track.apply(
            TrackCommand::Align {
                to: target,
                speed: SpeedCurve::Constant(1.25),
                at: frame(8_000),
            },
            out,
        ),
        3 => track.cue(target, SpeedCurve::Constant(1.25), out),
        _ => unreachable!("fixture command"),
    });
    assert!(matches!(result, Err(PlayError::Untimed)));
    assert!(lane_commands(&mut inbox).is_empty());
    assert_eq!(track.snapshot().position, before.position);
    assert_eq!(track.snapshot().status, before.status);
    assert_eq!(track.snapshot().mark, before.mark);
}

#[kithara::test]
fn an_alignment_replaces_older_future_speeds_without_cancelling_keylock() {
    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let segment = track.segment.id;
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Configure(
            TrackSettingsChange::Controls(WarpControlsChange::Pitch(Pitch::HELD)),
            When::Next,
        ),
    )
    .expect("initial keylock sequence");
    assert!(matches!(
        lane_commands(&mut inbox).as_slice(),
        [LaneCommand::Warp(WarpControlsChange::Pitch(Pitch::HELD))]
    ));
    track.settle_lane();
    assert_eq!(track.settings.config().controls().pitch(), Pitch::HELD);
    let obsolete = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed: SpeedCurve::Constant(1.5),
                at: When::At(frame(20_000)),
            },
            out,
        )
    })
    .expect("future old-source speed")
    .expect("speed sequence");
    let keylock = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Configure(
                TrackSettingsChange::Controls(WarpControlsChange::Pitch(Pitch::default())),
                When::At(frame(18_000)),
            ),
            out,
        )
    })
    .expect("independent future keylock")
    .expect("keylock sequence");
    let aligned = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Align {
                to: Position::from_secs(2),
                speed: SpeedCurve::Constant(1.25),
                at: frame(8_000),
            },
            out,
        )
    })
    .expect("new-source alignment")
    .expect("alignment sequence");
    assert_eq!(track.projected().speed(), 1.25);
    let fresh = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed: SpeedCurve::Constant(1.3),
                at: When::At(frame(22_000)),
            },
            out,
        )
    })
    .expect("fresh speed uses the aligned source")
    .expect("fresh speed sequence");
    assert_eq!(
        track
            .planned(frame(21_000), NonZeroU32::new(48_000).expect("rate"))
            .expect("projected new-source speed")
            .1,
        1.25,
        "pending old-source plans no longer participate in projection"
    );
    inbox.drain();
    let due = inbox
        .next_due(LaneFrame { segment, frame: 0 }, 8_001)
        .expect("earlier alignment");
    assert_eq!(due.seq(), aligned);
    due.apply(lane_applied(None, None));
    track.settle_lane();
    let answers: Vec<_> = std::iter::from_fn(|| track.lane_receipt()).collect();
    assert!(answers.iter().any(|answer| matches!(answer, Settled::Rejected { seq, reason: Rejection::Stale } if *seq == obsolete)), "{answers:?}");
    let due = inbox
        .next_due(
            LaneFrame {
                segment,
                frame: 18_000,
            },
            1,
        )
        .expect("keylock remains scheduled");
    assert_eq!(due.seq(), keylock);
    assert!(
        matches!(due.commands(), [LaneCommand::Warp(WarpControlsChange::Pitch(pitch))] if *pitch == Pitch::default())
    );
    due.apply(lane_applied(None, None));
    assert!(
        inbox
            .next_due(
                LaneFrame {
                    segment,
                    frame: 20_000
                },
                1
            )
            .is_none()
    );
    track.settle_lane();
    assert_eq!(track.settings.config().speed(), 1.25);
    assert_eq!(track.settings.config().controls().pitch(), Pitch::default());
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment,
                frame: 22_000,
            },
            1,
        )
        .expect("fresh speed survives");
    assert_eq!(due.seq(), fresh);
    due.apply(lane_applied(None, None));
    track.settle_lane();
    assert_eq!(track.settings.config().speed(), 1.3);
}

#[kithara::test]
fn independent_lane_speeds_keep_their_time_order_after_an_earlier_insertion() {
    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let segment = track.segment.id;
    let future = track
        .send_lane(
            LaneCommand::SetSpeed(SpeedCurve::Constant(1.5)),
            When::At(LaneFrame {
                segment,
                frame: 20_000,
            }),
        )
        .expect("independent future speed");
    let earlier = track
        .send_lane(
            LaneCommand::SetSpeed(SpeedCurve::Constant(1.25)),
            When::At(LaneFrame {
                segment,
                frame: 8_000,
            }),
        )
        .expect("independent earlier speed");
    assert_eq!(
        track
            .planned(frame(24_000), NonZeroU32::new(48_000).expect("rate"))
            .expect("complete independent schedule")
            .1,
        1.5
    );
    inbox.drain();
    for expected in [earlier, future] {
        let due = inbox
            .next_due(LaneFrame { segment, frame: 0 }, 24_001)
            .expect("both independent speed commands remain scheduled");
        assert_eq!(due.seq(), expected);
        assert!(due.basis().is_empty());
        due.apply(lane_applied(None, None));
    }
    track.settle_lane();
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .all(|operation| operation.applied)
    );
}

#[kithara::test]
fn a_pending_next_speed_still_blocks_projection_after_an_applied_timed_speed() {
    let (mut track, mut inbox) = playing_prepared(Duration::ZERO);
    let segment = track.segment.id;
    let mut rig = rig();
    in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed: SpeedCurve::Constant(1.0),
                at: When::At(frame(128)),
            },
            out,
        )
    })
    .expect("initial speed");
    inbox.drain();
    inbox
        .next_due(
            LaneFrame {
                segment,
                frame: 128,
            },
            1,
        )
        .expect("initial applied speed")
        .apply(lane_applied(None, None));
    track.settle_lane();
    let pending = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::SetSpeed {
                speed: SpeedCurve::Constant(1.25),
                at: When::Next,
            },
            out,
        )
    })
    .expect("public Next speed")
    .expect("speed sequence");
    assert_eq!(track.projected().speed(), 1.25);
    let rate = NonZeroU32::new(48_000).expect("rate");
    assert!(
        matches!(track.planned(frame(512), rate), Err(PlayError::NotReady)),
        "the valid Next speed has no known application frame"
    );
    inbox.drain();
    let due = inbox
        .next_due(
            LaneFrame {
                segment,
                frame: 256,
            },
            1,
        )
        .expect("Next speed remains valid");
    assert_eq!(due.seq(), pending);
    due.apply(lane_applied(None, None));
    track.settle_lane();
    assert_eq!(
        track
            .planned(frame(512), rate)
            .expect("settled speed has a frame")
            .1,
        1.25
    );
}

#[kithara::test]
#[case::inside_prefix(250, 0)]
#[case::past_media_zero(400, 224)]
fn planned_media_position_integrates_the_raw_prefix_before_clamping(
    #[case] at: i64,
    #[case] expected_ms: u64,
) {
    let mut track = track(A);
    track.extent.media_origin = Some(Duration::from_millis(576));
    track.segment.speed = 2.0;
    arm_playing(&mut track, Position::ZERO);
    let (position, speed) = track
        .planned(
            frame(at),
            NonZeroU32::new(1_000).expect("millisecond clock"),
        )
        .expect("known media projection");
    assert_eq!(position, Duration::from_millis(expected_ms));
    assert_eq!(speed, 2.0);
    assert_eq!(track.mark.expect("raw mark").position, Position::ZERO);
}

#[kithara::test]
#[case::trimmed(576, 2_000)]
#[case::untrimmed(0, 1_424)]
fn public_media_extent_uses_the_same_basis_as_public_position(
    #[case] visible_ms: u64,
    #[case] expected_ms: u64,
) {
    let spec = AudioSpec::stereo(NonZeroU32::new(1_000).expect("millisecond source clock"));
    let mut packets = kithara_render::mock::PacketRing::with_origin(
        spec,
        Duration::from_secs(2),
        1,
        Duration::from_millis(visible_ms),
    );
    let mut pcm = kithara_render::mock::chunk(spec, SegmentId::FIRST, 0, visible_ms, &[0.5; 2]);
    pcm.meta.media_origin = Some(Duration::from_millis(576));
    packets.push(kithara_render::PcmPacket::Chunk(Box::new(pcm)));
    let receiver = packets.receiver.take().expect("prepared source receiver");
    assert_eq!(packets.playhead().duration(), Some(Duration::from_secs(2)));
    let source = receiver.next_chunk_info().expect("immutable source packet");
    let mut rig = rig();
    let mut deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            mark: Some(SlotMark {
                session: frame(0),
                lane: LaneFrame {
                    segment: source.segment,
                    frame: source.lane_frame,
                },
                position: source.timestamp,
            }),
            source: Some(source),
            position: source.timestamp.as_secs_f64(),
            ..Default::default()
        }],
        ..Default::default()
    };
    for mark in [deck.slots[0].mark, None] {
        let mut track = track(A);
        track.seat = seated(A);
        deck.slots[0].mark = mark;
        deck.slots[0].source = Some(source);
        in_deck_pass(&mut rig, frame(0), &deck, |out| {
            track.observe(out);
            assert_eq!(
                track.snapshot().duration,
                Some(Duration::from_millis(expected_ms))
            );
        });
        deck.slots[0].source = Some(AudioChunkInfo {
            segment: source.segment.next(),
            media_end: Some(Duration::from_secs(999)),
            ..source
        });
        in_deck_pass(&mut rig, frame(0), &deck, |out| {
            track.observe(out);
            assert_eq!(
                track.snapshot().duration,
                Some(Duration::from_millis(expected_ms))
            );
        });
    }
    assert_eq!(packets.playhead().duration(), Some(Duration::from_secs(2)));
}

#[kithara::test]
fn planned_media_position_is_untimed_until_its_source_basis_is_known() {
    let mut track = track(A);
    track.extent.media_origin = None;
    track.position = Duration::from_secs(7);
    arm_playing(&mut track, Duration::from_secs(14));
    assert!(matches!(
        track.planned(frame(1_000), mock::SAMPLE_RATE),
        Err(PlayError::Untimed)
    ));
    assert_eq!(track.snapshot().position, Duration::from_secs(7));
    assert_eq!(track.snapshot().duration, None);
}

#[kithara::test]
#[case::media_position(2_000, 2_576)]
#[case::untrimmed_prefix(0, 250)]
async fn host_rate_change_keeps_raw_resume_custody_without_a_media_seek(
    #[case] media_ms: u64,
    #[case] raw_ms: u64,
) {
    let (mut track, mut inbox) = playing_prepared(Duration::from_millis(raw_ms));
    track.extent.media_origin = Some(Duration::from_millis(576));
    track.position = Duration::from_millis(media_ms);
    let mut rig = rig();
    let rate = NonZeroU32::new(48_000).expect("host rate");
    in_pass(&mut rig, frame(0), |out| {
        track.apply(TrackCommand::SetHostRate { rate }, out)
    })
    .expect("host rate change does not require a media seek");
    let commands = lane_commands(&mut inbox);
    assert!(matches!(
        commands.as_slice(),
        [LaneCommand::SetHostRate { rate: requested, .. }] if *requested == rate
    ));
    assert_eq!(track.snapshot().position, Duration::from_millis(media_ms));
    assert_eq!(track.extent.media_origin, Some(Duration::from_millis(576)));
    #[cfg(any(
        feature = "stretch-glide",
        feature = "stretch-signalsmith",
        feature = "stretch-bungee"
    ))]
    {
        let old_rate = NonZeroU32::new(48_000).expect("old PCM rate");
        let rate = NonZeroU32::new(44_100).expect("new PCM rate");
        let (mut track, inbox) = prepared_track();
        let old_spec = AudioSpec::stereo(old_rate);
        track.source_basis = Some(AudioChunkInfo {
            spec: old_spec,
            frames: 1,
            timestamp: Duration::ZERO,
            end_timestamp: old_spec.duration_for(1).expect("old native frame"),
            ..AudioChunkInfo::default()
        });
        arm_playing(&mut track, Duration::ZERO);
        let mut rig = core::rig();
        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::SetSpeed {
                speed: SpeedCurve::Constant(0.25),
                at: When::Next,
            },
        )
        .expect("actual preceding speed command");
        command_at_zero(&mut track, &mut rig, TrackCommand::SetHostRate { rate })
            .expect("actual new-generation command");
        let segment = track.segment.id;
        let mut source = curve_source(
            inbox,
            rate,
            0,
            std::num::NonZeroUsize::new(40).expect("quantum"),
        );
        let chunk = next_curve_chunk(&mut source);
        assert_eq!(chunk.meta.segment, segment);
        assert!(source.is_preloaded());
        rig.with_outbox(|out| track.tick(frame(0), out))
            .expect("actual ready receipt");
        let basis = track.source_basis.expect("prepared native PCM fact");
        assert_eq!(basis.spec.sample_rate, rate);
        assert_eq!(basis.timestamp, Duration::ZERO);
        assert_eq!(
            basis
                .source_span
                .expect("actual native input span")
                .output_frames(),
            8_192
        );
        assert_ne!(
            basis.frames, chunk.meta.frames,
            "the native fact must precede Warp output partitioning"
        );
        track.observed_source = Some(chunk.meta);
        track.extent.duration = Some(
            AudioSpec::stereo(rate)
                .duration_for(1_000)
                .expect("native EOF"),
        );
        arm_playing(
            &mut track,
            chunk
                .meta
                .source_span
                .expect("physical new-rate source law")
                .position_at(0)
                .expect("physical origin"),
        );
        assert_eq!(
            track.planned_end(rate).expect("new native EOF projection"),
            Some(frame(4_000))
        );
        track.geometry.declick = source.declick_frames();
        let landing = 1 + u64::try_from(track.geometry.declick.get()).expect("native declick");
        assert!(landing < 4_000);
        track
            .send_lane(
                LaneCommand::Jump {
                    to: Duration::from_nanos(56_689),
                },
                When::At(LaneFrame { segment, frame: 1 }),
            )
            .expect("future Jump on the new native lattice");
        let expected = i64::try_from(landing + 3_991).expect("exact raw Jump boundary");
        assert_eq!(
            track.planned_end(rate).expect("new native Jump projection"),
            Some(frame(expected))
        );
    }
    #[cfg(all(
        not(target_arch = "wasm32"),
        feature = "symphonia",
        feature = "resample-rubato",
        any(
            feature = "stretch-glide",
            feature = "stretch-signalsmith",
            feature = "stretch-bungee"
        )
    ))]
    if media_ms == 2_000 {
        assert_source_end_resume_endpoint().await;
    }
}

#[cfg(all(
    not(target_arch = "wasm32"),
    feature = "symphonia",
    feature = "resample-rubato",
    any(
        feature = "stretch-glide",
        feature = "stretch-signalsmith",
        feature = "stretch-bungee"
    )
))]
#[kithara::hang_watchdog]
async fn assert_source_end_resume_endpoint() {
    use kithara_audio::{Audio, AudioConfig, AudioSource, Fetch, SourceEnd, TrackStep};
    use kithara_file::{File, FileConfig, FileSrc};

    let old_rate = NonZeroU32::new(48_000).expect("old host rate");
    let rate = NonZeroU32::new(44_100).expect("new host rate");
    let native_spec = AudioSpec::stereo(rate);
    let old_spec = AudioSpec::stereo(old_rate);
    let pools = pools();
    let directory = super::TestTempDir::new();
    let path = directory.path().join("source-end-resume.wav");
    std::fs::write(
        &path,
        kithara_test_fixtures::assets::fixed_constant_wav_cd_quarter_882().bytes(),
    )
    .expect("twenty milliseconds of PCM");
    let file = FileConfig::for_src(FileSrc::Local(path))
        .store(super::AssetStore::builder(pools.clone()).build())
        .extension("wav")
        .build();
    let config = AudioConfig::<File<TestPools>, crate::PlaybackResamplerBackend>::for_stream(file)
        .hint("wav".to_owned())
        .host_sample_rate(old_rate)
        .decoder(
            kithara_audio::AudioDecoderConfig::builder()
                .backend(kithara_decode::DecoderBackend::Symphonia)
                .gapless_mode(kithara_decode::GaplessMode::Disabled)
                .build(),
        )
        .build();
    let mut audio = Audio::prepare(
        config,
        Arc::new(kithara_stream::mock::NoopWorkerWake),
        pools.clone(),
    )
    .await
    .expect("real WAV source");
    let old = loop {
        hang_tick!();
        let _ = audio.prepare_deferred();
        audio.finish_deferred();
        match audio.step_track() {
            TrackStep::Produced(Fetch::Data { data, .. }) => {
                hang_reset!();
                break data;
            }
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Failed(failure) | TrackStep::Produced(Fetch::Failure { failure }) => {
                panic!("old generation failed: {failure:?}")
            }
            _ => panic!("old generation must produce PCM"),
        }
    };
    assert_eq!(old.meta.spec.sample_rate, old_rate);
    audio.commit_source_end(SourceEnd::new(1, old_rate), old.meta);

    let (mut track, inbox) = prepared_track();
    track.source_basis = Some(old.meta);
    track.extent.media_origin = audio.media_origin();
    track.extent.duration = audio
        .media_end()
        .zip(track.extent.media_origin)
        .map(|(end, origin)| end.checked_sub(origin).expect("actual old media extent"));
    arm_playing(
        &mut track,
        old_spec.duration_for(1).expect("retained old source end"),
    );
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Constant(0.25),
            at: When::Next,
        },
    )
    .expect("actual quarter-speed command");
    command_at_zero(&mut track, &mut rig, TrackCommand::SetHostRate { rate })
        .expect("actual source recreation command");
    assert!(track.observed_source.is_none());
    assert!(track.mark.is_none());
    assert!(matches!(track.planned_end(rate), Err(PlayError::Untimed)));
    let backend = *StretchKind::all()
        .iter()
        .find(|backend| {
            backend
                .capabilities()
                .contains(kithara_warp::WarpCapabilities::RATE)
        })
        .expect("rate backend");
    let warp = kithara_warp::Warp::new(
        (),
        &kithara_warp::WarpConfig::builder()
            .backend(backend)
            .render_quantum_frames(std::num::NonZeroUsize::new(40).expect("quantum"))
            .build(),
    );
    let mut source = kithara_render::WarpSource::new(
        audio,
        warp.renderer(old_spec, pools.clone()),
        old_spec,
        pools,
        kithara_render::LaneSetup {
            inbox,
            preload_chunks: std::num::NonZeroUsize::MIN,
            declick: kithara_dsp::param::SmootherConfig::default(),
        },
    );
    let first = next_curve_chunk(&mut source);
    rig.with_outbox(|out| track.tick(frame(0), out))
        .expect("real prepared receipt");
    let native = source
        .native_pcm_basis()
        .expect("Audio-owned native PCM basis");
    assert_eq!(native.spec.sample_rate, rate);
    let (landing, denominator) = kithara_audio::source_lattice_position(
        &native,
        old_spec.duration_for(1).expect("retained old source end"),
    )
    .expect("native PCM landing");
    assert_eq!(
        landing,
        denominator.get(),
        "the nearest new native frame is one"
    );
    assert_eq!(native.frame_offset, 1);
    assert_eq!(
        native.timestamp,
        native_spec.duration_for(1).expect("new native frame one")
    );
    let basis = track.source_basis.expect("actual pre-Warp input basis");
    let input = basis
        .source_geometry()
        .expect("retained source-clock input");
    assert_eq!(input.sample_rate(), old_rate);
    assert_eq!(
        input.source_ratio_at(0),
        Some((1, std::num::NonZeroU128::MIN))
    );
    assert_eq!(basis.frame_offset, native.frame_offset);
    assert_eq!(
        kithara_audio::source_lattice_position(&basis, Duration::from_millis(20))
            .expect("physical EOF on the retained input lattice"),
        (
            141_107,
            std::num::NonZeroU128::new(160).expect("retained endpoint phase")
        ),
    );
    let first_span = first.meta.source_span.expect("actual Warp source law");
    assert_eq!(first_span.sample_rate(), rate);
    assert_eq!(
        first_span.source_ratio_at(0),
        Some((
            147,
            std::num::NonZeroU128::new(160).expect("retained raw phase")
        ))
    );
    assert_eq!(source.media_end(), Some(Duration::from_millis(20)));
    track.observed_source = Some(first.meta);
    track.extent.media_origin = source.media_origin();
    track.extent.duration = source
        .media_end()
        .zip(track.extent.media_origin)
        .map(|(end, origin)| end.checked_sub(origin).expect("media extent"));
    arm_playing(
        &mut track,
        first
            .meta
            .source_span
            .expect("resumed source mapping")
            .position_at(0)
            .expect("physical resume position"),
    );
    let before = track.planned_end(rate).expect("forecast before source EOF");
    let mut metadata = vec![first.meta];
    loop {
        hang_tick!();
        let _ = source.prepare_deferred();
        source.finish_deferred();
        match source.step_track() {
            TrackStep::Produced(Fetch::Data { data, .. }) => {
                source.admitted();
                metadata.push(data.meta);
                hang_reset!();
            }
            TrackStep::Eof | TrackStep::Produced(Fetch::NaturalEof) => break,
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Failed(failure) | TrackStep::Produced(Fetch::Failure { failure }) => {
                panic!("resumed generation failed: {failure:?}")
            }
        }
    }
    let final_span = metadata
        .last()
        .expect("physical tail")
        .source_span
        .expect("tail law");
    let (endpoint, endpoint_denominator) = final_span
        .source_ratio_at(final_span.output_frames())
        .expect("exact physical EOF");
    assert_eq!(final_span.sample_rate(), rate);
    assert_eq!(
        (endpoint, endpoint_denominator),
        (
            141_107,
            std::num::NonZeroU128::new(160).expect("retained endpoint phase")
        )
    );
    let endpoint_denominator =
        endpoint_denominator.get() * u128::from(final_span.sample_rate().get());
    let physical = metadata
        .iter()
        .find_map(|meta| {
            let span = meta.source_span.expect("physical source law");
            (0..=span.output_frames()).find_map(|offset| {
                let (position, denominator) = span
                    .source_ratio_at(offset)
                    .expect("exact source coordinate");
                let denominator = denominator.get() * u128::from(span.sample_rate().get());
                (position * endpoint_denominator >= endpoint * denominator).then(|| {
                    frame(i64::try_from(meta.lane_frame + offset).expect("physical session EOF"))
                })
            })
        })
        .expect("first physical EOF boundary");
    assert_eq!(
        physical,
        frame(3_524),
        "881 real remaining native PCM frames at quarter speed"
    );
    assert_eq!(source.media_end(), Some(Duration::from_millis(20)));
    track.extent.duration = source
        .media_end()
        .zip(source.media_origin())
        .map(|(end, origin)| end.checked_sub(origin).expect("reconciled media extent"));
    let after = track.planned_end(rate).expect("forecast after source EOF");
    assert_eq!(
        (before, after),
        (Some(physical), Some(physical)),
        "SourceEnd frame 1/48000 must keep the same endpoint clock before and after EOF"
    );
}

#[kithara::test]
#[case::resume_without_pending_lane(false)]
#[case::resume_with_pending_lane(true)]
async fn stopped_raw_mark_stays_raw_while_pause_and_resume_publish_media_position(
    #[case] pending_lane: bool,
) {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "media-stop-resume").await;
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Play {
            at: When::At(frame(0)),
        },
    );
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    track.extent.media_origin = Some(Duration::from_millis(576));
    let stopped = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Pause {
            at: When::At(frame(128)),
        },
    )
    .expect("native Stop");
    let mut stopped_receipts = rig.block(frame(128), 2.576);
    let receipt = stopped_receipts
        .iter()
        .find(|receipt| receipt.seq == stopped)
        .expect("Stop owner receipt");
    assert!(matches!(receipt.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert!(receipt.batch.commands.iter().any(|part| matches!(part,
        DeckPart::Returned(Returned::Stopped { slot: A, resume: Some(mark) })
            if mark.position == Duration::from_millis(2_576)
    )));
    settle(&mut track, &mut rig, &mut stopped_receipts);
    assert_eq!(
        track.resume.expect("raw pause resume").position,
        Duration::from_millis(2_576)
    );
    assert_eq!(track.snapshot().position, Duration::from_secs(2));
    assert_eq!(
        track.snapshot().status,
        TrackStatus::Paused {
            at: Duration::from_secs(2)
        }
    );

    if pending_lane {
        rig.with_outbox(|out| {
            track.apply(
                TrackCommand::Configure(TrackSettingsChange::Speed(1.25), When::Next),
                out,
            )
        })
        .expect("live scope")
        .expect("pending lane speed");
    }
    rig.with_outbox(|out| {
        track.apply(
            TrackCommand::Play {
                at: When::At(frame(256)),
            },
            out,
        )
    })
    .expect("live scope")
    .expect("resume");
    let commands = lane_commands(&mut inbox);
    if pending_lane {
        assert!(commands.iter().any(|command| matches!(command,
            LaneCommand::Segment { from, .. } if *from == Duration::from_millis(2_576)
        )));
    } else {
        assert!(
            commands.is_empty(),
            "a ready paused segment resumes without a seek"
        );
        let mut resumed = rig.block(frame(256), 2.576);
        settle(&mut track, &mut rig, &mut resumed);
        assert_eq!(
            track.snapshot().status,
            TrackStatus::Playing { since: frame(256) }
        );
    }
    assert_eq!(track.snapshot().position, Duration::from_secs(2));

    if !pending_lane {
        let paused = command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Pause {
                at: When::At(frame(384)),
            },
        )
        .expect("second Stop");
        let mut paused_receipts = rig.block(frame(384), 2.576);
        let old_mark = paused_receipts
            .iter()
            .find(|receipt| receipt.seq == paused)
            .expect("second Stop owner receipt")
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
            .expect("renderer-owned stopped mark");
        settle(&mut track, &mut rig, &mut paused_receipts);
        assert_eq!(track.resume, Some(old_mark));

        let target = Duration::from_secs(10);
        let raw_target = Duration::from_millis(10_576);
        let deck = crate::DeckSnapshot {
            slots: vec![SlotSnapshot {
                state: SlotState::Stopped,
                mark: Some(old_mark),
                position: old_mark.position.as_secs_f64(),
                source: Some(AudioChunkInfo {
                    segment: old_mark.lane.segment,
                    media_origin: track.extent.media_origin,
                    media_end: track.extent.duration,
                    ..AudioChunkInfo::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let sought = old_mark.lane.segment.next();
        let seek = in_deck_pass(&mut rig, frame(384), &deck, |out| {
            let seek = track
                .apply(TrackCommand::Seek { to: target }, out)
                .expect("paused seek")
                .expect("seek adoption");
            assert_eq!(track.segment.id, sought);
            assert!(!track.segment.ready);
            assert_eq!(
                track
                    .apply(
                        TrackCommand::Play {
                            at: When::At(frame(512)),
                        },
                        out,
                    )
                    .expect("Play waits for the seek lane"),
                None
            );
            assert_eq!(track.segment.id, sought, "Play preserves the admitted seek");
            let snapshot = track.snapshot();
            assert_eq!(snapshot.segment, sought);
            assert_eq!(snapshot.mark, None);
            assert_eq!(snapshot.consumed_epoch, None);
            seek
        });
        inbox.drain();
        let due = inbox.next_due(old_mark.lane, 1).expect("seek lane command");
        assert!(matches!(due.commands(),
            [LaneCommand::Segment { id, from, .. }]
                if *id == sought && *from == raw_target
        ));
        due.apply(lane_applied(None, Some(sought)));
        assert!(
            inbox.next_due(old_mark.lane, 1).is_none(),
            "immediate Play does not add a backwards segment"
        );
        rig.with_outbox(|out| track.tick(frame(512), out))
            .expect("ready seek tick");
        assert_eq!(track.snapshot().position, target);
        let mut receipts = rig.block(frame(512), raw_target.as_secs_f64());
        let settled = settle(&mut track, &mut rig, &mut receipts);
        assert!(
            settled
                .iter()
                .any(|settled| { matches!(settled, Settled::Applied { seq, .. } if *seq == seek) })
        );
        assert_eq!(track.segment.id, sought);
        assert_eq!(
            track.snapshot().status,
            TrackStatus::Playing { since: frame(512) }
        );
        assert_eq!(track.snapshot().position, target);
    }
}

#[kithara::test]
#[kithara::hang_watchdog(ctx = String)]
#[case::known_raw_mark(Some(2_576), 2_000, 2_576)]
#[case::commanded_media_without_a_raw_mark(None, 2_000, 2_576)]
#[case::untrimmed_prefix(Some(250), 0, 250)]
async fn cancelled_parked_repeat_restores_the_raw_coordinate_without_reapplying_media_origin(
    #[case] mark_ms: Option<u64>,
    #[case] media_ms: u64,
    #[case] expected_raw_ms: u64,
) {
    let mut rig = rig();
    let (mut track, mut inbox) = loaded(&mut rig, A, "media-parked-repeat").await;
    rig.with_outbox(|out| track.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("live scope")
        .expect("initial Start");
    let mut started = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut started);
    let original = track.segment.id;
    let original_basis = track.source_basis.expect("original prepared input basis");
    track.extent.media_origin = Some(Duration::from_millis(576));
    track.position = Duration::from_millis(media_ms);
    let mark = mark_ms.map(|raw_ms| playing_mark(original, Duration::from_millis(raw_ms)));
    let deck = crate::DeckSnapshot {
        slots: vec![SlotSnapshot {
            state: SlotState::Playing,
            mark,
            position: mark.map_or(0.0, |mark| mark.position.as_secs_f64()),
            source: Some(AudioChunkInfo {
                segment: original,
                media_origin: track.extent.media_origin,
                media_end: track.extent.duration,
                ..AudioChunkInfo::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let repeated = in_deck_pass(&mut rig, frame(0), &deck, |out| {
        track
            .apply(TrackCommand::PlayAfter { track: A }, out)
            .expect("repeat preparation")
            .expect("parked repeat")
    });
    assert_eq!(track.snapshot().mark, mark);
    assert_eq!(
        track
            .adoptions
            .inflight
            .last()
            .expect("repeat adoption")
            .parked
            .map(|(segment, position)| (segment.id, position)),
        Some((original, Duration::from_millis(expected_raw_ms)))
    );
    rig.with_outbox(|out| track.apply(TrackCommand::Supersede, out))
        .expect("live scope")
        .expect("cancel repeat");
    let mut refused = rig.block(frame(0), 0.0);
    assert!(refused.iter().any(|receipt| receipt.seq == repeated
        && matches!(receipt.outcome, Outcome::Rejected(Rejection::Stale))));
    settle(&mut track, &mut rig, &mut refused);
    assert_eq!(track.segment.id, original);
    inbox.drain();
    let mut restored = false;
    while let Some(due) = inbox.next_due(LaneFrame::default(), 1) {
        hang_tick!(format!("restoring raw repeat segment {original:?}"));
        restored |= due.commands().iter().any(|command| {
            matches!(command,
                LaneCommand::Segment { id, from, .. }
                    if *id == original && *from == Duration::from_millis(expected_raw_ms)
            )
        });
        due.apply(lane_applied(None, Some(original)));
        hang_reset!();
    }
    assert!(
        restored,
        "the cancelled adoption restores its actual raw segment position"
    );
    track.settle_lane();
    assert_eq!(track.source_basis, Some(original_basis));
    assert_eq!(track.snapshot().position, Duration::from_millis(media_ms));
    assert_eq!(rig.mixer.held(A), Some(track.item));
}

fn finish_open_at_rate(
    rig: &mut DeckRig<TestPools>,
    track: &mut Track,
    load_seq: Seq,
    opened_rate: u32,
    host_rate: u32,
) -> (Inbox<LaneProtocol>, Duration) {
    let origin = Duration::from_millis(13);
    let opened_spec = AudioSpec::stereo(NonZeroU32::new(opened_rate).expect("opened rate"));
    rig.opens.drain();
    let mut request = rig.opens.next_due((), 1).expect("one load request");
    let DispatcherCommand::Load(load) = request.commands_mut().pop().expect("load command") else {
        panic!("expected Load command");
    };
    let inbox = load.inbox;
    let info = AudioChunkInfo {
        spec: opened_spec,
        frames: 1_024,
        timestamp: origin,
        end_timestamp: origin + opened_spec.duration_for(1_024).expect("chunk duration"),
        media_origin: Some(origin),
        segment: SegmentId::FIRST,
        lane_frame: 0,
        ..AudioChunkInfo::default()
    };
    let mut ring = kithara_render::mock::PacketRing::with_duration(opened_spec, None, 2);
    ring.push(kithara_render::PcmPacket::Chunk(Box::new(
        kithara_signal::AudioChunk::new(
            info,
            kithara_test_utils::bufpool::sample_buffer(&pools(), &[0.25; 2_048]),
        ),
    )));
    let opened = OpenedTrack {
        pcm: Box::new(ring.receiver.take().expect("fixture receiver")),
        src: "https://example.com/song.mp3".into(),
        playhead: ring.playhead(),
        abr: None,
        metadata: Box::default(),
    };
    request.apply(Dispatched::Loaded(kithara_render::mock::loaded(
        load_seq, opened,
    )));
    let receipt = rig.dispatcher.receipts().next().expect("load receipt");

    let mut output = mock::output(None).get();
    output.sample_rate = crate::SessionSampleRate::new(Some(host_rate), 44_100);
    let deck = crate::DeckSnapshot::default();
    let pass = crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    track.settle(TrackReceipt::Loaded(receipt), &mut out);
    (inbox, origin)
}

#[kithara::test]
fn a_rate_change_during_open_keeps_the_ramp_at_the_new_segment_origin() {
    let mut rig = rig();
    let mut track = track(A);
    let seq = load(&mut track, &mut rig, Position::ZERO);
    let curve = SpeedCurve::Ramp {
        to: 1.5,
        frames: std::num::NonZeroU64::new(128).expect("ramp length"),
    };
    let sent = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: curve.clone(),
            at: When::Next,
        },
    );
    assert!(sent.is_none());
    let (mut inbox, origin) = finish_open_at_rate(&mut rig, &mut track, seq, 44_100, 48_000);
    let segment = SegmentId::FIRST.next();
    assert_eq!(track.segment.id, segment);
    assert_eq!(track.prepared_speed(), Some(&curve));
    assert_eq!(track.snapshot().speed, 1.0);
    inbox.drain();
    let previous = LaneFrame {
        segment: SegmentId::FIRST,
        frame: 1_024,
    };
    let due = inbox.next_due(previous, 1).expect("rate rebuild");
    let rebuild = due.seq();
    assert!(matches!(due.commands(), [
        LaneCommand::SetSpeed(SpeedCurve::Constant(1.0)),
        LaneCommand::Segment { id, from, speed },
        LaneCommand::SetHostRate { id: rate_id, rate },
    ] if *id == segment && *from == origin && *speed == curve
        && *rate_id == segment && rate.get() == 48_000));
    due.apply(lane_applied(None, Some(segment)));
    track.settle_lane();
    assert!(matches!(
        track.lane_receipt(),
        Some(Settled::Applied { seq, at }) if seq == rebuild && at == previous
    ));
    assert!(track.segment.ready);
    assert_eq!(track.prepared_speed(), Some(&curve));
    assert_eq!(track.projected().speed(), 1.5);
    let mut mark = playing_mark(segment, origin);
    mark.lane.frame = 64;
    track.mark = Some(mark);
    assert_eq!(track.snapshot().speed, 1.25);
}

#[kithara::test]
#[case::seated_mismatch(true, 44_100, 48_000)]
#[case::unseated_mismatch(false, 44_100, 48_000)]
#[case::seated_matching(true, 48_000, 48_000)]
fn accept_opened_rebuilds_when_live_pass_rate_differs_from_opened_pcm(
    #[case] seated_slot: bool,
    #[case] opened_rate: u32,
    #[case] host_rate: u32,
) {
    let mut rig = rig();
    let mut track = track(A);
    if !seated_slot {
        track.seat = Seat::Unseated;
    }
    let seq = load(&mut track, &mut rig, Position::ZERO);
    let (mut inbox, origin) =
        finish_open_at_rate(&mut rig, &mut track, seq, opened_rate, host_rate);
    let commands = lane_commands(&mut inbox);
    let mismatch = opened_rate != host_rate;
    if mismatch {
        assert_eq!(track.segment.id, SegmentId::FIRST.next());
        assert!(
            matches!(
                commands.as_slice(),
                [
                    LaneCommand::Segment { id: seg_id, from, .. },
                    LaneCommand::SetHostRate { id: rate_id, rate },
                ] if *seg_id == SegmentId::FIRST.next()
                    && *rate_id == SegmentId::FIRST.next()
                    && *from == origin
                    && rate.get() == host_rate
            ),
            "expected Segment+SetHostRate batch at origin, got {commands:?}"
        );
    } else {
        assert_eq!(track.segment.id, SegmentId::FIRST);
        assert!(
            commands.is_empty(),
            "matching rate must not emit rebuild commands: {commands:?}"
        );
    }

    if seated_slot {
        rig.ring.publish().expect("publish deck batch");
        rig.inbox.drain();
        let deck_rig = &mut *rig;
        let mut scope = deck_rig.inbox.scope(deck_rig.scope).expect("deck scope");
        let due = scope.next_due(frame(0), 1).expect("Attach batch");
        let expected_segment = if mismatch {
            SegmentId::FIRST.next()
        } else {
            SegmentId::FIRST
        };
        assert!(
            due.commands().iter().any(
                |part| matches!(part, DeckPart::Attach { segment, .. } if *segment == expected_segment)
            ),
            "Attach must bind segment {expected_segment:?}: {:?}",
            due.commands()
        );
        assert!(
            !due.commands()
                .iter()
                .any(|part| matches!(part, DeckPart::Start { .. })),
            "Attach must not Start before rebuilt segment is ready: {:?}",
            due.commands()
        );
    }
}
