use super::{
    A, AudioSpec, B, BLOCK, CrossfadeCurve, CrossfadeSettings, DeckEqChange, DeckEvent,
    DeckMixerConfig, DeckPart, DeckRefusal, Duration, Fade, FadeDir, GainDb, LEVEL, NonZeroU32,
    Outcome, PacketRing, PcmPacket, PlayerTrack, RATE, Rejection, Returned, Seconds, SegmentId,
    SessionEpoch, Slot, SlotState, When, assert_applied_at, at, chunk, constant_half, eq_layout,
    frame_at, kithara, mixer, mixer_without_declick, outcome_of, pcm, pcm_samples, receipts,
    render, render_frames, render_frames_in, send, send_on, shape,
};
use crate::mock::pcm_fixture::{PcmFixture, chunk as fixture_chunk};

#[kithara::test(tokio)]
async fn a_detached_slot_refuses_the_chain_behind_it(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: pcm(constant_half, 0.005),
                segment: SegmentId::FIRST,
            },
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: B,
                pcm: pcm(constant_half, 60.0),
                segment: SegmentId::FIRST,
            },
        ],
    );
    assert!(crate::mock::apply_initial_batch(
        &mut mixer.mixer,
        &mut mixer.inbox.0
    ));
    let chain = send(
        &mut ends,
        When::Deferred,
        vec![DeckPart::Chain { from: A, to: B }],
    );
    send(&mut ends, When::Next, vec![DeckPart::Detach { slot: B }]);
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: B,
                pcm: pcm(constant_half, 60.0),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );

    render(&mut mixer, 0);
    render(&mut mixer, BLOCK);

    assert!(matches!(
        outcome_of(&receipts(&mut ends), chain),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::Empty { slot: B }))
    ));
    assert_eq!(
        mixer.track(B).map(PlayerTrack::state),
        Some(SlotState::Stopped)
    );
}

#[kithara::test(tokio)]
async fn an_attach_to_an_occupied_slot_is_refused(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    let first = send(
        &mut ends,
        When::Next,
        vec![DeckPart::Attach {
            item_id: kithara_events::TrackId::allocate(),
            slot: A,
            pcm: pcm(constant_half, 60.0),
            segment: SegmentId::FIRST,
        }],
    );
    let second = send(
        &mut ends,
        When::Next,
        vec![DeckPart::Attach {
            item_id: kithara_events::TrackId::allocate(),
            slot: A,
            pcm: pcm(constant_half, 60.0),
            segment: SegmentId::FIRST,
        }],
    );

    render(&mut mixer, 0);

    let receipts = receipts(&mut ends);
    assert!(matches!(
        outcome_of(&receipts, second),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::Occupied { slot: A }))
    ));
    assert_eq!(
        mixer
            .track(A)
            .and_then(|track| track.slot_binding(SessionEpoch::new(0)))
            .map(|binding| binding.attachment()),
        Some(first)
    );
}

#[kithara::test(tokio)]
async fn a_band_cut_lowers_the_deck_output_in_the_next_block(constant_half: &'static [u8]) {
    const CUT_DB: f32 = -12.0;
    let (mut mixer, mut ends) = mixer();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: pcm(constant_half, 60.0),
                segment: SegmentId::FIRST,
            },
            DeckPart::Eq(DeckEqChange::Layout(eq_layout(&[GainDb::DEFAULT]))),
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );
    render(&mut mixer, 0);
    let open = render(&mut mixer, BLOCK)[BLOCK - 1];

    let layout = ends.deck.snapshot.read().eq.layout().expect("EQ layout");
    send(
        &mut ends,
        When::Next,
        vec![DeckPart::Eq(DeckEqChange::Gain {
            band: 0,
            layout,
            gain: GainDb::from(CUT_DB),
        })],
    );
    let cut = render(&mut mixer, 2 * BLOCK)[BLOCK - 1];

    let expected = open * 10f32.powf(CUT_DB / 20.0);
    assert!(open > 0.1, "the deck sounds before the cut: {open}");
    assert!(
        (cut - expected).abs() < 1e-3,
        "cut {cut}, expected {expected} from {open}"
    );
}

#[kithara::test(tokio)]
async fn a_full_event_ring_counts_its_overflows(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer();
    let slots = DeckMixerConfig::default().slots().get();
    let capacity = slots * 16;
    for _ in 0..=capacity {
        send(
            &mut ends,
            When::Next,
            vec![
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot: A,
                    pcm: pcm(constant_half, 0.001),
                    segment: SegmentId::FIRST,
                },
                DeckPart::Start {
                    slot: A,
                    fade: Fade::Declick,
                },
            ],
        );
        render(&mut mixer, 0);
        send(&mut ends, When::Next, vec![DeckPart::Detach { slot: A }]);
        render(&mut mixer, 0);
        drop(receipts(&mut ends));
    }

    let snapshot = ends.snapshot.read();
    assert_eq!(snapshot.metrics.event_overflows(), 1);
    assert_eq!(ends.events.drain().count(), capacity);
}

#[kithara::test(native, tokio)]
async fn waiting_for_seek_pcm_does_not_open_an_underrun() {
    const SOUGHT_FRAMES: usize = BLOCK / 2;
    let mut fixture = PcmFixture::new(8, false).await;
    fixture
        .push(PcmPacket::Chunk(Box::new(fixture_chunk(
            SegmentId::FIRST,
            &[LEVEL; 2 * BLOCK],
        ))))
        .expect("old segment PCM with a declick tail");
    let item = kithara_events::TrackId::allocate();
    let (mut mixer, mut ends) = mixer();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                slot: A,
                item_id: item,
                pcm: Box::new(fixture.receiver.take().expect("receiver")),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );
    render(&mut mixer, 0);
    drop(receipts(&mut ends));

    let segment = SegmentId::FIRST.next();
    send(
        &mut ends,
        When::Next,
        vec![DeckPart::Adopt { slot: A, segment }],
    );
    let tail = render(&mut mixer, BLOCK);
    assert!(tail.iter().any(|sample| *sample > 0.01));
    let track = mixer.track(A).expect("the track stays seated");
    assert!(track.mark(frame_at(2 * BLOCK)).is_none());
    let events = ends.events.drain().collect::<Vec<_>>();
    assert!(
        events.is_empty(),
        "the seek is awaiting its first PCM: {events:?}"
    );
    assert_eq!(ends.deck.snapshot.read().metrics.underruns(), 0);

    fixture
        .push(PcmPacket::Chunk(Box::new(fixture_chunk(
            segment,
            &[LEVEL; SOUGHT_FRAMES],
        ))))
        .expect("first PCM of the sought segment");
    let sought = render(&mut mixer, 2 * BLOCK);
    assert!(sought.iter().any(|sample| *sample > 0.01));
    let mark = mixer
        .track(A)
        .and_then(|track| track.mark(frame_at(3 * BLOCK)))
        .expect("the sought segment has played");
    assert_eq!(mark.lane.segment, segment);
    assert!(matches!(
        ends.events.drain().collect::<Vec<_>>().as_slice(),
        [DeckEvent::UnderrunStarted { slot, item: owner, at, .. },
         DeckEvent::UnderrunEnded { slot: ended_slot, item: ended_owner, at: ended_at, frames, recovered: true, .. },
         DeckEvent::UnderrunStarted { slot: next_slot, item: next_owner, at: next_at, .. }]
            if *slot == A && *owner == item && *at == frame_at(BLOCK)
                && *ended_slot == A && *ended_owner == item && *ended_at == frame_at(2 * BLOCK)
                && usize::try_from(*frames).expect("frame count") == BLOCK
                && *next_slot == A && *next_owner == item && *next_at == frame_at(2 * BLOCK + SOUGHT_FRAMES)
    ));
    assert_eq!(ends.deck.snapshot.read().metrics.underruns(), 2);
    send(&mut ends, When::Next, vec![DeckPart::Detach { slot: A }]);
    render(&mut mixer, 3 * BLOCK);
    assert!(matches!(
        ends.events.drain().collect::<Vec<_>>().as_slice(),
        [DeckEvent::UnderrunEnded { slot, item: owner, at, frames, recovered: false, .. }]
            if *slot == A && *owner == item && *at == frame_at(3 * BLOCK)
                && usize::try_from(*frames).expect("frame count") == BLOCK - SOUGHT_FRAMES
    ));
}

#[kithara::test(native, tokio)]
#[case::pause(DeckPart::Stop { slot: A, fade: Fade::Declick })]
#[case::seek(DeckPart::Adopt { slot: A, segment: SegmentId::FIRST.next() })]
#[case::detach(DeckPart::Detach { slot: A })]
async fn a_transport_reset_finishes_the_active_underrun_once(#[case] reset: DeckPart) {
    let mut fixture = PcmFixture::new(8, false).await;
    let mut prepared = fixture_chunk(SegmentId::FIRST, &[0.25; BLOCK]);
    prepared.meta.media_origin = Some(Duration::ZERO);
    fixture
        .push(PcmPacket::Chunk(Box::new(prepared)))
        .expect("prepared PCM");
    let resource = Box::new(fixture.receiver.take().expect("receiver"));
    let item = kithara_events::TrackId::allocate();
    let (mut mixer, mut ends) = mixer();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                slot: A,
                item_id: item,
                pcm: resource,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );
    render(&mut mixer, 0);
    assert!(ends.events.drain().next().is_none());
    render(&mut mixer, BLOCK);
    let position = AudioSpec::mono(NonZeroU32::new(48_000).expect("rate"))
        .duration_for(u64::try_from(BLOCK).expect("block frames"))
        .expect("block duration");
    assert!(matches!(
        ends.events.drain().collect::<Vec<_>>().as_slice(),
        [DeckEvent::UnderrunStarted { slot, item: actual, at, position: Some(actual_position) }]
            if *slot == A && *actual == item && *at == frame_at(BLOCK) && *actual_position == position
    ));
    drop(receipts(&mut ends));
    let seeking = matches!(reset, DeckPart::Adopt { .. });
    send(&mut ends, When::Next, vec![reset]);
    render(&mut mixer, 2 * BLOCK);
    let events = ends.events.drain().collect::<Vec<_>>();
    assert!(
        matches!(
            events.first(),
            Some(DeckEvent::UnderrunEnded { slot, item: actual, at, frames, position: Some(actual_position), recovered: false })
                if *slot == A && *actual == item && *at == frame_at(2 * BLOCK)
                    && usize::try_from(*frames).expect("frame count") == BLOCK && *actual_position == position
        ),
        "the original window finishes with its complete missing-frame count: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    DeckEvent::UnderrunStarted { .. } | DeckEvent::UnderrunEnded { .. }
                )
            })
            .count(),
        1
    );
    if seeking {
        let pending = mixer.deck.tracks.at(A).expect("adopted track");
        assert_eq!(
            pending.source_info(),
            None,
            "old geometry is not published for the adopted segment"
        );
        assert!(pending.mark(frame_at(2 * BLOCK)).is_none());
        send(&mut ends, When::Next, vec![DeckPart::Detach { slot: A }]);
        render(&mut mixer, 3 * BLOCK);
        assert!(matches!(
            ends.events.drain().collect::<Vec<_>>().as_slice(),
            [DeckEvent::UnderrunStarted { slot, item: owner, at, .. },
             DeckEvent::UnderrunEnded { slot: ended_slot, item: ended_owner, at: ended_at, frames, recovered: false, .. }]
                if *slot == A && *owner == item && *at == frame_at(2 * BLOCK)
                    && *ended_slot == A && *ended_owner == item && *ended_at == frame_at(3 * BLOCK)
                    && usize::try_from(*frames).expect("frame count") == BLOCK
        ));
    }
}

#[kithara::test(native)]
#[case::realtime_staged(false, false)]
#[case::realtime_private(true, false)]
#[case::offline_staged(false, true)]
#[case::offline_private(true, true)]
fn a_parked_cut_requests_pcm_through_a_tempo_ramp(#[case] private: bool, #[case] offline: bool) {
    use std::num::NonZeroU128;

    use kithara_events::TrackId;
    use kithara_signal::{ExponentialApproach, FrameCount, SourceSpan};

    let (mut mixer, mut ends) = mixer_without_declick();
    let spec = AudioSpec::stereo(NonZeroU32::new(RATE).unwrap());
    let duration = Duration::from_secs(12);
    let item = TrackId::allocate();
    let segment = SegmentId::FIRST;
    let ramp = ExponentialApproach::new(1.0, 124.0 / 120.0, 240.0).unwrap();
    let span = |lane, frames| {
        SourceSpan::approaching(0, NonZeroU128::MIN, ramp, lane, spec.sample_rate, frames).unwrap()
    };
    let packet = |lane, frames, sample| {
        let map = span(lane, frames);
        let samples = vec![sample; usize::try_from(frames).unwrap() * 2];
        let mut chunk = chunk(spec, segment, lane, 0, &samples);
        chunk.meta.media_origin = Some(Duration::ZERO);
        chunk.meta.source_span = Some(map);
        PcmPacket::Chunk(Box::new(chunk))
    };
    let wake = kithara_worker::Wake::default();
    let mut incoming = PacketRing::with_wake(spec, duration, 3, 3, offline, wake.clone());
    let mut outgoing = PacketRing::new(spec, duration, 2);
    outgoing.push(packet(0, 4096, 0.125));
    let mut basis = vec![(A, None)];
    let mut setup = vec![
        DeckPart::Attach {
            slot: A,
            item_id: item,
            pcm: Box::new(outgoing.receiver.take().unwrap()),
            segment,
        },
        DeckPart::Start {
            slot: A,
            fade: Fade::Declick,
        },
    ];
    let to = if private { A } else { B };
    let mut cut = vec![DeckPart::ContinueSource {
        from: A,
        to,
        window: FrameCount::new(128),
    }];
    let pcm = Box::new(incoming.receiver.take().unwrap());
    if private {
        cut.push(DeckPart::Replace {
            slot: A,
            item_id: item,
            pcm,
            segment,
        });
    } else {
        basis.push((B, None));
        setup.push(DeckPart::Attach {
            slot: B,
            item_id: item,
            pcm,
            segment,
        });
        cut.push(DeckPart::Fade {
            slot: A,
            dir: FadeDir::Out,
            envelope: crate::mock::envelope(CrossfadeSettings {
                duration: Seconds(0.0),
                ..Default::default()
            }),
        });
    }
    cut.push(DeckPart::Start {
        slot: to,
        fade: Fade::Declick,
    });
    let attached = send_on(&mut ends, When::Next, &basis, setup);
    let _ = render(&mut mixer, 0);
    drop(receipts(&mut ends));
    for (_, owner) in &mut basis {
        *owner = Some(attached);
    }
    let _ = kithara_worker::mock::flush_deferred(&wake);
    let seq = send_on(&mut ends, at(BLOCK), &basis, cut);
    let held = render_frames(&mut mixer, BLOCK, 128);
    assert!(held.iter().all(|sample| (*sample - 0.125).abs() < 1e-6));
    assert!(receipts(&mut ends).is_empty(), "the cut stays parked");
    let frame = BLOCK + 128;
    let incoming_frame = u64::try_from(frame).unwrap();
    let stale = packet(0, incoming_frame, -0.25);
    let aligned = packet(incoming_frame, 128, 0.375);
    let deliver = move || {
        incoming.push(stale);
        incoming.push(aligned);
    };
    if offline {
        let writer = kithara_platform::thread::spawn_named("continuation-pcm", move || {
            kithara_test_utils::wait_until_blocking(
                Duration::from_secs(1),
                "offline continuation demand",
                || kithara_worker::mock::wake_state(&wake).0 > 0,
            )
            .expect("offline preparation requests the incoming PCM");
            deliver();
        });
        let scope = mixer.mixer.scope;
        crate::offline::prepare_mixer(
            &mut mixer.mixer,
            mixer.inbox.0.scope(scope),
            frame_at(frame),
            2,
            spec.sample_rate,
        );
        writer.join().unwrap();
    } else {
        assert_eq!(
            kithara_worker::mock::wake_state(&wake),
            (0, true),
            "the callback defers incoming PCM demand"
        );
        deliver();
    }
    let first = render_frames(&mut mixer, frame, 2);
    assert!(first.iter().all(|sample| (*sample - 0.375).abs() < 1e-6));
    let replies = receipts(&mut ends);
    let (_, outcome, parts) = replies.iter().find(|(id, ..)| *id == seq).unwrap();
    assert_applied_at(outcome, frame);
    assert!(parts.iter().any(|part| matches!(part, DeckPart::Returned(Returned::SourceContinued { mark, .. }) if mark.lane.frame == incoming_frame && mark.position == span(0, 4096).position_at(incoming_frame).unwrap())));
}

enum ContinuationOutcome {
    Cut,
    Ahead,
    Pause,
    Hole,
    Rate,
    Closed,
    Axis,
    Owed,
    OwedFailed { behind: bool },
    OwedClosed { behind: bool },
    FadeIn,
    GainRamp,
}

#[kithara::test]
#[case::silent_slot(false, ContinuationOutcome::Cut)]
#[case::replace(true, ContinuationOutcome::Cut)]
#[case::waits_for_a_cue_ahead_of_the_consumed_mark(false, ContinuationOutcome::Ahead)]
#[case::replace_waits_for_a_cue_ahead_of_the_consumed_mark(true, ContinuationOutcome::Ahead)]
#[case::paused_while_parked(false, ContinuationOutcome::Pause)]
#[case::rejects_a_hole_in_a_private_receiver(true, ContinuationOutcome::Hole)]
#[case::rejects_a_later_rate_change(true, ContinuationOutcome::Rate)]
#[case::refuses_a_staged_receiver_closed_while_parked(false, ContinuationOutcome::Closed)]
#[case::refuses_a_private_receiver_closed_while_parked(true, ContinuationOutcome::Closed)]
#[case::refuses_an_axis_restart_while_parked(false, ContinuationOutcome::Axis)]
#[case::waits_for_a_session_dropout_to_be_repaid(false, ContinuationOutcome::Owed)]
#[case::refuses_a_failed_private_head_while_owed(true, ContinuationOutcome::OwedFailed { behind: false })]
#[case::refuses_a_failed_staged_head_while_owed(false, ContinuationOutcome::OwedFailed { behind: false })]
#[case::refuses_a_private_receiver_closed_while_owed(true, ContinuationOutcome::OwedClosed { behind: false })]
#[case::refuses_a_private_failure_behind_stale_pcm_while_owed(true, ContinuationOutcome::OwedFailed { behind: true })]
#[case::refuses_a_staged_failure_behind_stale_pcm_while_owed(false, ContinuationOutcome::OwedFailed { behind: true })]
#[case::refuses_a_private_close_behind_stale_pcm_while_owed(true, ContinuationOutcome::OwedClosed { behind: true })]
#[case::refuses_a_staged_close_behind_stale_pcm_while_owed(false, ContinuationOutcome::OwedClosed { behind: true })]
#[case::replace_keeps_a_running_fade_in(true, ContinuationOutcome::FadeIn)]
#[case::replace_keeps_a_running_gain_program(true, ContinuationOutcome::GainRamp)]
fn a_source_continuation_catches_up_to_the_executed_pcm_cut(
    #[case] replace: bool,
    #[case] expected: ContinuationOutcome,
) {
    use kithara_events::TrackId;
    use kithara_signal::SourceSpan;

    let (mut mixer, mut ends) = mixer_without_declick();
    let spec = AudioSpec::stereo(NonZeroU32::new(RATE).unwrap());
    let duration = Duration::from_secs(12);
    let mut outgoing = PacketRing::new(spec, duration, 2);
    let mut incoming = PacketRing::new(spec, duration, 3);
    let incoming_spec = AudioSpec::stereo(NonZeroU32::new(RATE * 2).unwrap());
    let packet = |lane, origin, frames, value, source: AudioSpec, advance| {
        let scale = u64::from(source.sample_rate.get() / RATE);
        let raw = origin + 2 * scale * lane;
        let samples = vec![value; usize::try_from(frames * 2).unwrap()];
        let mut packet = chunk(spec, SegmentId::FIRST, lane, raw, &samples);
        packet.meta.media_origin = Some(source.duration_for(origin).unwrap());
        packet.meta.source_span = SourceSpan::new(
            raw,
            raw + advance * scale * frames,
            source.sample_rate,
            frames,
        );
        PcmPacket::Chunk(Box::new(packet))
    };
    let owed = matches!(
        expected,
        ContinuationOutcome::Owed
            | ContinuationOutcome::OwedFailed { .. }
            | ContinuationOutcome::OwedClosed { .. }
    );
    let delivered = if owed {
        u64::try_from(BLOCK).unwrap()
    } else {
        4096
    };
    outgoing.push(packet(0, 500, delivered, 0.125, spec, 2));
    let ahead = matches!(expected, ContinuationOutcome::Ahead);
    if ahead {
        incoming.push(packet(640, 2048, 128, 0.375, incoming_spec, 2));
    } else {
        incoming.push(packet(0, 2048, 128, -0.25, incoming_spec, 2));
    }
    let item = TrackId::allocate();
    let to = if replace { A } else { B };
    let mut initial = vec![
        DeckPart::Attach {
            slot: A,
            item_id: item,
            pcm: Box::new(outgoing.receiver.take().unwrap()),
            segment: SegmentId::FIRST,
        },
        DeckPart::Start {
            slot: A,
            fade: if matches!(expected, ContinuationOutcome::FadeIn) {
                Fade::Crossfade(crate::mock::envelope(CrossfadeSettings {
                    duration: Seconds(1.0),
                    curve: CrossfadeCurve::Linear,
                    ..Default::default()
                }))
            } else {
                Fade::Declick
            },
        },
    ];
    if owed {
        initial.push(DeckPart::Clock {
            slot: A,
            clock: crate::bridge::TrackClock::Session,
        });
    }
    if !replace {
        initial.push(DeckPart::Attach {
            slot: B,
            item_id: item,
            pcm: Box::new(incoming.receiver.take().unwrap()),
            segment: SegmentId::FIRST,
        });
    }
    let initial_basis = if replace {
        vec![(A, None)]
    } else {
        vec![(A, None), (B, None)]
    };
    let initial = send_on(&mut ends, When::Next, &initial_basis, initial);
    let _ = render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let mut owner = initial;
    if matches!(expected, ContinuationOutcome::GainRamp) {
        let observed = ends.deck.snapshot.read().slots[0];
        let knot = |frame, value, shape| {
            crate::bridge::ParameterKnot::new(frame_at(frame), value, shape).unwrap()
        };
        let program = crate::bridge::SlotGainProgram::new(vec![
            knot(BLOCK, 1.0, crate::bridge::CurveShape::LINEAR),
            knot(BLOCK + 4096, 0.0, crate::bridge::CurveShape::HOLD),
        ])
        .unwrap();
        owner = send_on(
            &mut ends,
            at(BLOCK),
            &[(A, Some(initial))],
            vec![DeckPart::GainProgram {
                slot: A,
                binding: observed.binding.unwrap(),
                authority: observed.output.authority(),
                program,
            }],
        );
    }
    let basis = if replace {
        vec![(A, Some(owner))]
    } else {
        vec![(A, Some(owner)), (B, Some(initial))]
    };
    let mut parts = vec![DeckPart::ContinueSource {
        from: A,
        to,
        window: kithara_signal::FrameCount::new(128),
    }];
    if replace {
        parts.push(DeckPart::Replace {
            slot: A,
            item_id: item,
            pcm: Box::new(incoming.receiver.take().unwrap()),
            segment: SegmentId::FIRST,
        });
    } else {
        parts.push(DeckPart::Fade {
            slot: A,
            dir: FadeDir::Out,
            envelope: crate::mock::envelope(CrossfadeSettings {
                duration: Seconds(0.0),
                ..Default::default()
            }),
        });
    }
    parts.push(DeckPart::Start {
        slot: to,
        fade: Fade::Declick,
    });
    let transition = send_on(&mut ends, at(BLOCK), &basis, parts);

    let held = render_frames(&mut mixer, BLOCK, 128);
    let missed = if owed { 0.0 } else { 0.125 };
    let enveloped = matches!(
        expected,
        ContinuationOutcome::FadeIn | ContinuationOutcome::GainRamp
    );
    assert!(enveloped || held.iter().all(|sample| (*sample - missed).abs() < 1e-6));
    let premature = receipts(&mut ends);
    let foreign = matches!(expected, ContinuationOutcome::GainRamp).then_some(owner);
    assert!(
        premature.iter().all(|(seq, ..)| Some(*seq) == foreign),
        "the incomplete cut retains its owned batch: {premature:?}"
    );
    assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);

    let applied_at = BLOCK + 128;
    if let ContinuationOutcome::OwedFailed { behind } | ContinuationOutcome::OwedClosed { behind } =
        expected
    {
        let failed = matches!(expected, ContinuationOutcome::OwedFailed { .. });
        if behind {
            incoming.push(packet(128, 2048, 64, -0.25, incoming_spec, 2));
        }
        if failed {
            incoming.push(PcmPacket::Failed {
                segment: SegmentId::FIRST,
                failure: kithara_audio::TrackFailureKind::SourceCancelled,
            });
        } else {
            drop(incoming);
        }
        let _ = render_frames(&mut mixer, applied_at, 1);
        let replies = receipts(&mut ends);
        let expected = if failed {
            DeckRefusal::SourceRange { slot: to }
        } else {
            DeckRefusal::SourceContinuation { slot: to }
        };
        assert!(
            matches!(
                outcome_of(&replies, transition),
                Outcome::Rejected(Rejection::Refused(refusal)) if *refusal == expected
            ),
            "a terminal incoming head refuses the parked cut: {replies:?}"
        );
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
        return;
    }
    if matches!(expected, ContinuationOutcome::Pause) {
        let pause = send_on(
            &mut ends,
            at(applied_at),
            &[(A, Some(initial))],
            vec![DeckPart::Stop {
                slot: A,
                fade: Fade::Declick,
            }],
        );
        let _ = render_frames(&mut mixer, applied_at, 1);
        let replies = receipts(&mut ends);
        assert_applied_at(outcome_of(&replies, pause), applied_at);
        assert!(matches!(
            outcome_of(&replies, transition),
            Outcome::Rejected(Rejection::Stale)
        ));
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Stopped);
        assert_eq!(mixer.track(B).unwrap().state(), SlotState::Stopped);
        return;
    }
    if matches!(expected, ContinuationOutcome::Closed) {
        drop(incoming);
        let still_playing = render_frames(&mut mixer, applied_at, 1);
        assert!((still_playing[0] - 0.125).abs() < 1e-6);
        let replies = receipts(&mut ends);
        assert!(matches!(
            outcome_of(&replies, transition),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::SourceContinuation { slot }))
                if *slot == to
        ));
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
        return;
    }
    if matches!(expected, ContinuationOutcome::Axis) {
        incoming.push(packet(128, 2048, 512, -0.25, incoming_spec, 2));
        incoming.push(packet(640, 2048, 128, 0.375, incoming_spec, 2));
        let _ = render_frames_in(&mut mixer, SessionEpoch::new(1), applied_at, 1);
        let replies = receipts(&mut ends);
        assert!(matches!(
            outcome_of(&replies, transition),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::AxisRestarted))
        ));
        assert_eq!(mixer.track(B).unwrap().state(), SlotState::Stopped);
        return;
    }
    if owed {
        outgoing.push(packet(delivered, 500, 4096, 0.125, spec, 2));
        incoming.push(packet(128, 2048, 512, -0.25, incoming_spec, 2));
        incoming.push(packet(640, 2048, 256, 0.375, incoming_spec, 2));
        let repaid = render_frames(&mut mixer, applied_at, 1);
        assert!(
            (repaid[0] - 0.125).abs() < 1e-6,
            "the outgoing slot repays its dropout before the cut: {repaid:?}"
        );
        assert!(
            receipts(&mut ends)
                .iter()
                .all(|(seq, ..)| *seq != transition),
            "the same parked batch waits for the repaid mark"
        );
        let first = render_frames(&mut mixer, applied_at + 1, 1);
        assert!(
            (first[0] - 0.375).abs() < 1e-6,
            "actual first PCM frame: {first:?}"
        );
        let replies = receipts(&mut ends);
        let (_, result, parts) = replies.iter().find(|(seq, ..)| *seq == transition).unwrap();
        assert_applied_at(result, applied_at + 1);
        let mark = parts
            .iter()
            .find_map(|part| match part {
                DeckPart::Returned(Returned::SourceContinued { mark, .. }) => Some(mark),
                _ => None,
            })
            .expect("the applied cut carries the first incoming mark");
        assert_eq!(mark.session, frame_at(applied_at + 1));
        assert_eq!(mark.lane.frame, 641);
        return;
    }
    if matches!(expected, ContinuationOutcome::Hole) {
        incoming.push(packet(129, 2048, 512, -0.25, incoming_spec, 2));
        let still_playing = render_frames(&mut mixer, applied_at, 1);
        assert!((still_playing[0] - 0.125).abs() < 1e-6);
        let replies = receipts(&mut ends);
        assert!(matches!(
            outcome_of(&replies, transition),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::SourceRange { slot: A }))
        ));
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
        return;
    }
    if !ahead {
        incoming.push(packet(128, 2048, 512, -0.25, incoming_spec, 2));
    }
    if matches!(expected, ContinuationOutcome::Rate) {
        incoming.push(packet(640, 2048, 64, 0.375, incoming_spec, 2));
        incoming.push(packet(704, 2048, 64, 0.375, incoming_spec, 3));
        let still_playing = render_frames(&mut mixer, applied_at, 1);
        assert!((still_playing[0] - 0.125).abs() < 1e-6);
        let replies = receipts(&mut ends);
        assert!(matches!(
            outcome_of(&replies, transition),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::SourceMotion { slot: A }))
        ));
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
        return;
    }
    if !ahead {
        incoming.push(packet(640, 2048, 128, 0.375, incoming_spec, 2));
    }
    let first = render_frames(&mut mixer, applied_at, 2);
    if enveloped {
        let gains = [
            held[126] / 0.125,
            held[127] / 0.125,
            first[0] / 0.375,
            first[1] / 0.375,
        ];
        let steps = gains
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .collect::<Vec<_>>();
        assert!(steps[0].abs() > 1e-5, "the envelope is moving: {gains:?}");
        assert!(
            steps.iter().all(|step| (step - steps[0]).abs() < 1e-6),
            "the continued slot keeps its running envelope: {gains:?}"
        );
        let replies = receipts(&mut ends);
        let (_, result, _) = replies.iter().find(|(seq, ..)| *seq == transition).unwrap();
        assert_applied_at(result, applied_at);
        return;
    }
    assert!(
        first.iter().all(|sample| (*sample - 0.375).abs() < 1e-6),
        "the continued slot sounds its aligned signal once: {first:?}"
    );
    let replies = receipts(&mut ends);
    let (_, result, parts) = replies.iter().find(|(seq, ..)| *seq == transition).unwrap();
    assert_applied_at(result, applied_at);
    let mark = parts
        .iter()
        .find_map(|part| match part {
            DeckPart::Returned(Returned::SourceContinued {
                to: slot,
                mark,
                media_origin,
            }) => {
                assert_eq!(*slot, to);
                assert_eq!(*media_origin, incoming_spec.duration_for(2048).unwrap());
                Some(mark)
            }
            _ => None,
        })
        .expect("the applied cut carries the first incoming mark");
    assert_eq!(mark.session, frame_at(applied_at));
    assert_eq!(mark.lane.frame, 640);
    assert_eq!(
        mark.position,
        incoming_spec.duration_for(2048 + 4 * 640).unwrap()
    );
}

#[kithara::test]
#[case::start_before_replace(A)]
#[case::replace_another_sounding_slot(B)]
fn a_continuation_rejects_invalid_receiver_ownership(#[case] to: Slot) {
    let (mut mixer, mut ends) = mixer_without_declick();
    let item = kithara_events::TrackId::allocate();
    let pcm = |level| pcm_samples(1.0, &vec![level; BLOCK * 8], false);
    let start = DeckPart::Start {
        slot: to,
        fade: Fade::Declick,
    };
    let mut initial = vec![
        DeckPart::Attach {
            slot: A,
            item_id: item,
            pcm: pcm(0.125),
            segment: SegmentId::FIRST,
        },
        DeckPart::Start {
            slot: A,
            fade: Fade::Declick,
        },
    ];
    let mut basis = vec![(A, None)];
    if to == B {
        initial.extend([
            DeckPart::Attach {
                slot: B,
                item_id: kithara_events::TrackId::allocate(),
                pcm: pcm(0.25),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: B,
                fade: Fade::Declick,
            },
        ]);
        basis.push((B, None));
    }
    let attached = send_on(&mut ends, When::Next, &basis, initial);
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    for (_, authority) in &mut basis {
        *authority = Some(attached);
    }

    let mut parts = vec![
        DeckPart::ContinueSource {
            from: A,
            to,
            window: kithara_signal::FrameCount::new(128),
        },
        DeckPart::Replace {
            slot: to,
            item_id: item,
            pcm: pcm(-0.25),
            segment: SegmentId::FIRST,
        },
    ];
    if to == A {
        parts.insert(1, start);
    } else {
        parts.extend([
            start,
            DeckPart::Fade {
                slot: A,
                dir: FadeDir::Out,
                envelope: crate::mock::envelope(CrossfadeSettings {
                    duration: Seconds(0.0),
                    ..Default::default()
                }),
            },
        ]);
    }
    let transition = send_on(&mut ends, at(BLOCK), &basis, parts);
    let frame = render_frames(&mut mixer, BLOCK, 1);
    let replies = receipts(&mut ends);
    let outcome = outcome_of(&replies, transition);
    assert!(
        matches!(
            outcome,
            Outcome::Rejected(Rejection::Refused(DeckRefusal::SourceContinuation { slot }))
                if *slot == to
        ),
        "invalid continuation changed the deck: {outcome:?}",
    );
    for (slot, _) in basis {
        assert_eq!(mixer.track(slot).unwrap().state(), SlotState::Playing);
    }
    let old = if to == A { 0.125 } else { 0.375 };
    assert!((frame[0] - old).abs() < 1e-6, "outgoing PCM: {frame:?}");
}
