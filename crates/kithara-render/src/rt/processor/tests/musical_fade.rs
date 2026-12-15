use std::num::NonZeroU16;

use kithara_sync::{SessionAnchor, SessionBeat, Tempo, TempoStep, TempoTrajectory};
use kithara_warp::RenderContext;

use super::*;
use crate::{CrossfadeEnvelope, CrossfadeLength, PcmReceiver};

const BLOCK_FRAMES: usize = 256;

fn musical_mixer(rate: NonZeroU32) -> (TestMixer, TestEnds) {
    const BLOCK_U32: u32 = 256;

    let shape = StreamShape::new(NonZeroU32::new(BLOCK_U32).expect("block"), rate);
    let config = DeckMixerConfig::builder()
        .eq_bands(0)
        .sample_rate(rate)
        .declick(SmootherConfig {
            smooth_seconds: 0.0,
            ..SmootherConfig::default()
        })
        .build();
    mixer_with_shape(config, Vec::new(), 64, shape)
}

fn two_bar_admitted(start: i64, rate: NonZeroU32) -> (TempoTrajectory, CrossfadeEnvelope) {
    let tempo = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::DEFAULT,
        },
        NonZeroU16::new(4).expect("meter"),
        rate,
    );
    let settings = CrossfadeSettings {
        curve: CrossfadeCurve::Linear,
        depth: 1.0,
        duration: CrossfadeLength::Bars(NonZeroU16::new(2).expect("bars")),
        position: 0.5,
    };
    let admitted = settings
        .admit(SessionFrame::new(start), Some(&tempo))
        .expect("admitted envelope");
    (tempo, admitted)
}

fn active_anchors(anchors: &[SessionAnchor], cursor: i64, count: usize) -> &[SessionAnchor] {
    let block_end = SessionFrame::new(cursor + i64::try_from(count).expect("count"));
    let start = anchors
        .partition_point(|anchor| anchor.frame() <= SessionFrame::new(cursor))
        .saturating_sub(1);
    let end = anchors.partition_point(|anchor| anchor.frame() < block_end);
    &anchors[start..end]
}

fn take_fade_envelopes(parts: Vec<DeckPart>) -> (CrossfadeEnvelope, CrossfadeEnvelope) {
    let mut iter = parts.into_iter().filter_map(|part| match part {
        DeckPart::Start {
            fade: Fade::Crossfade(env),
            ..
        }
        | DeckPart::Fade { envelope: env, .. } => Some(env),
        _ => None,
    });
    let incoming = iter.next().expect("incoming envelope");
    let outgoing = iter.next().expect("outgoing envelope");
    assert!(iter.next().is_none());
    (incoming, outgoing)
}

fn dc_packets(rate: NonZeroU32, sample: f32, frames: usize) -> (PacketRing, Box<PcmReceiver>) {
    let spec = AudioSpec::stereo(rate);
    let mut packets = PacketRing::new(spec, Duration::from_secs(60), 2);
    let samples = vec![sample; frames * 2];
    packets.push(PcmPacket::Chunk(Box::new(chunk(
        spec,
        SegmentId::FIRST,
        0,
        0,
        &samples,
    ))));
    let receiver = Box::new(packets.receiver.take().expect("receiver"));
    (packets, receiver)
}

fn render_with_tempos(
    mixer: &mut TestMixer,
    rate: NonZeroU32,
    epoch: SessionEpoch,
    start: i64,
    frames: usize,
    tempos: &[SessionAnchor],
) -> Vec<f32> {
    let mut left = vec![0.0; frames];
    let mut right = vec![0.0; frames];
    let inputs: [&[f32]; 0] = [];
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    let start_frame = SessionFrame::new(start);
    let output = OutputContext::new(
        start_frame..SessionFrame::new(start + i64::try_from(frames).expect("frames")),
        rate,
        epoch,
        None,
    )
    .expect("output context");
    let context = RenderContext::new(output, tempos).expect("render context");
    render_tempo_block_realtime(mixer, &context, start_frame, &mut buffers, frames);
    assert_eq!(left, right);
    left
}

#[kithara::rtsan_forbid_blocking]
fn render_tempo_block_realtime(
    mixer: &mut TestMixer,
    context: &RenderContext<'_>,
    start: SessionFrame,
    buffers: &mut ProcBuffers,
    frames: usize,
) {
    let level = mixer.inbox.scope(mixer.mixer.scope).expect("live scope");
    mixer
        .mixer
        .render_block(Some(level), Some(context), start, buffers, frames);
}

#[kithara::test]
fn queued_musical_fade_batch_rebases_both_voices_on_pre_start_tempo_edit() {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let (mut mixer, mut ends) = musical_mixer(rate);
    let epoch = SessionEpoch::new(0);
    let fade_start = 10_000_i64;
    let (admission_tempo, admitted) = two_bar_admitted(fade_start, rate);

    let (_packets_a, receiver_a) = dc_packets(rate, 1.0, 20_000);
    let (_packets_b, receiver_b) = dc_packets(rate, 0.5, 20_000);
    let instant = crate::mock::envelope(
        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5).expect("instant"),
    );
    let attached = send_on(
        &mut ends,
        When::At(SessionFrame::new(0)),
        &[(A, None), (B, None)],
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: receiver_a,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(instant),
            },
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: B,
                pcm: receiver_b,
                segment: SegmentId::FIRST,
            },
        ],
    );

    let base_anchors = [admission_tempo.anchor_at(SessionFrame::new(0))];
    let first = render_with_tempos(&mut mixer, rate, epoch, 0, BLOCK_FRAMES, &base_anchors);
    assert!(first.iter().all(|&sample| (sample - 1.0).abs() < 1.0e-6));
    assert_applied_at(outcome_of(&receipts(&mut ends), attached), 0);

    let mut cursor = i64::try_from(BLOCK_FRAMES).expect("block");
    while cursor < 4_000 {
        let count = BLOCK_FRAMES.min(usize::try_from(4_000 - cursor).expect("remaining"));
        let pcm = render_with_tempos(&mut mixer, rate, epoch, cursor, count, &base_anchors);
        assert!(pcm.iter().all(|&sample| (sample - 1.0).abs() < 1.0e-6));
        cursor += i64::try_from(count).expect("count");
    }

    // Queue the manual 2-bar transition batch at fade_start BEFORE introducing the tempo edit.
    let fade_seq = send_on(
        &mut ends,
        When::At(SessionFrame::new(fade_start)),
        &[(A, Some(attached)), (B, Some(attached))],
        vec![
            DeckPart::Start {
                slot: B,
                fade: Fade::Crossfade(admitted),
            },
            DeckPart::Fade {
                slot: A,
                envelope: admitted,
                dir: FadeDir::Out,
            },
        ],
    );

    let mut actual_tempo = admission_tempo;
    actual_tempo
        .push(SessionFrame::new(5_000), Tempo::new(60.0).expect("60 bpm"))
        .expect("pre-start tempo");
    actual_tempo
        .push(SessionFrame::new(12_000), Tempo::DEFAULT)
        .expect("mid-fade tempo");
    let anchors = [
        actual_tempo.anchor_at(SessionFrame::new(0)),
        actual_tempo.anchor_at(SessionFrame::new(5_000)),
        actual_tempo.anchor_at(SessionFrame::new(12_000)),
    ];

    let mut applied_envelopes = None;
    let mut faded_events = Vec::new();
    let mut rendered = Vec::new();
    while cursor < 15_200 {
        let count = BLOCK_FRAMES.min(usize::try_from(15_200 - cursor).expect("remaining"));
        let block_tempos = active_anchors(&anchors, cursor, count);
        let pcm = render_with_tempos(&mut mixer, rate, epoch, cursor, count, block_tempos);
        if cursor >= fade_start {
            rendered.extend_from_slice(&pcm);
        } else if cursor + i64::try_from(count).expect("count") > fade_start {
            let offset = usize::try_from(fade_start - cursor).expect("offset");
            assert!(
                pcm[..offset]
                    .iter()
                    .all(|&sample| (sample - 1.0).abs() < 1.0e-6)
            );
            rendered.extend_from_slice(&pcm[offset..]);
        } else {
            assert!(pcm.iter().all(|&sample| (sample - 1.0).abs() < 1.0e-6));
        }
        for (seq, outcome, parts) in receipts(&mut ends) {
            if seq == fade_seq {
                assert_applied_at(&outcome, usize::try_from(fade_start).expect("start"));
                applied_envelopes = Some(take_fade_envelopes(parts));
            }
        }
        for event in ends.events.drain() {
            if let DeckEvent::Faded { slot, at } = event {
                assert_eq!(slot, A);
                faded_events.push(at);
            }
        }
        cursor += i64::try_from(count).expect("count");
    }

    let expected_start = actual_tempo.beat_at(SessionFrame::new(fade_start));
    let expected_end = SessionBeat::new(f64::from(expected_start) + 8.0).expect("end");
    let (incoming, outgoing) = applied_envelopes.expect("fade batch applied");
    assert_eq!(incoming, outgoing, "both voices carry one rebased envelope");
    assert_eq!(incoming.beats(), Some((expected_start, expected_end)));
    assert_ne!(incoming, admitted);
    assert_eq!(faded_events, [SessionFrame::new(15_003)]);

    for (frame, &sample) in rendered.iter().enumerate() {
        let session = SessionFrame::new(fade_start + i64::try_from(frame).expect("frame"));
        let progress = ((f64::from(actual_tempo.beat_at(session)) - f64::from(expected_start))
            / 8.0)
            .clamp(0.0, 1.0);
        let expected = (1.0 - progress) + 0.5 * progress;
        assert!(
            (f64::from(sample) - expected).abs() < 1.0e-6,
            "frame {frame}: {sample} != {expected}"
        );
    }
    assert!(rendered[1] < 1.0);
    assert!((rendered[5_003] - 0.5).abs() < 1.0e-6);
}

#[kithara::test]
fn queued_musical_stop_rebases_deadline_and_refuses_missing_tempo_clock() {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let (mut mixer, mut ends) = musical_mixer(rate);
    let epoch = SessionEpoch::new(0);
    let fade_start = 10_000_i64;
    let (admission_tempo, admitted) = two_bar_admitted(fade_start, rate);

    let (_packets_a, receiver_a) = dc_packets(rate, 1.0, 25_000);
    let instant = crate::mock::envelope(
        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5).expect("instant"),
    );
    let seq_attach_a = send_on(
        &mut ends,
        When::At(SessionFrame::new(0)),
        &[(A, None)],
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: receiver_a,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(instant),
            },
        ],
    );
    let base_anchors = [admission_tempo.anchor_at(SessionFrame::new(0))];
    let _ = render_with_tempos(&mut mixer, rate, epoch, 0, BLOCK_FRAMES, &base_anchors);
    assert_applied_at(outcome_of(&receipts(&mut ends), seq_attach_a), 0);

    let unclocked_seq = send(
        &mut ends,
        When::At(SessionFrame::new(512)),
        vec![DeckPart::Fade {
            slot: A,
            envelope: admitted,
            dir: FadeDir::In,
        }],
    );
    let _ = render_with_tempos(&mut mixer, rate, epoch, 256, BLOCK_FRAMES, &[]);
    let _ = render_with_tempos(&mut mixer, rate, epoch, 512, BLOCK_FRAMES, &[]);
    assert!(matches!(
        outcome_of(&receipts(&mut ends), unclocked_seq),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::CrossfadeClock))
    ));

    // Queue Stop(Crossfade) at 10_000 while tempo is 120 BPM, then push 60 BPM at 5_000.
    let stop_seq = send_on(
        &mut ends,
        When::At(SessionFrame::new(fade_start)),
        &[(A, Some(seq_attach_a))],
        vec![DeckPart::Stop {
            slot: A,
            fade: Fade::Crossfade(admitted),
        }],
    );

    let mut actual_tempo = admission_tempo;
    actual_tempo
        .push(SessionFrame::new(5_000), Tempo::new(60.0).expect("60 bpm"))
        .expect("pre-start tempo");
    let anchors = [
        actual_tempo.anchor_at(SessionFrame::new(0)),
        actual_tempo.anchor_at(SessionFrame::new(5_000)),
    ];

    let mut stopped_session = None;
    let mut faded_at = None;
    let mut cursor = 768_i64;
    while cursor < 18_500 {
        let count = BLOCK_FRAMES.min(usize::try_from(18_500 - cursor).expect("remaining"));
        let block_tempos = active_anchors(&anchors, cursor, count);
        let _ = render_with_tempos(&mut mixer, rate, epoch, cursor, count, block_tempos);
        for (seq, outcome, parts) in receipts(&mut ends) {
            if seq == stop_seq {
                assert!(
                    cursor + i64::try_from(count).expect("count") >= 18_000,
                    "Stop must not settle before its rebased 18_000 deadline"
                );
                assert_applied_at(&outcome, usize::try_from(fade_start).expect("start"));
                let mark = parts
                    .into_iter()
                    .find_map(|part| match part {
                        DeckPart::Returned(Returned::Stopped { slot: A, resume }) => Some(resume),
                        _ => None,
                    })
                    .expect("Stopped part")
                    .expect("resume mark");
                stopped_session = Some(mark.session);
            }
        }
        for event in ends.events.drain() {
            if let DeckEvent::Faded { slot: A, at } = event {
                faded_at = Some(at);
            }
        }
        cursor += i64::try_from(count).expect("count");
    }

    assert_eq!(faded_at, Some(SessionFrame::new(18_000)));
    assert_eq!(stopped_session, Some(SessionFrame::new(18_000)));
    assert_eq!(mixer.track(A).expect("track").state(), SlotState::Stopped);
}

fn start_playing_slot_a(
    rate: NonZeroU32,
    anchors: &[SessionAnchor],
) -> (TestMixer, TestEnds, PacketRing) {
    let (mut mixer, mut ends) = musical_mixer(rate);
    let (packets, receiver) = dc_packets(rate, 1.0, 20_000);
    let instant = crate::mock::envelope(
        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5).expect("instant"),
    );
    let attach_seq = send(
        &mut ends,
        When::At(SessionFrame::new(0)),
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: A,
                pcm: receiver,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Crossfade(instant),
            },
        ],
    );
    let first = render_with_tempos(
        &mut mixer,
        rate,
        SessionEpoch::new(0),
        0,
        BLOCK_FRAMES,
        anchors,
    );
    assert!(first.iter().all(|&sample| (sample - 1.0).abs() < 1.0e-6));
    assert_applied_at(outcome_of(&receipts(&mut ends), attach_seq), 0);
    (mixer, ends, packets)
}

fn replacement_envelope(bars: Option<u16>, tempo: &TempoTrajectory, at: i64) -> CrossfadeEnvelope {
    let duration = bars.map_or(Seconds(10.0), |bars| {
        CrossfadeLength::Bars(NonZeroU16::new(bars).expect("nonzero bars"))
    });
    CrossfadeSettings {
        duration,
        curve: CrossfadeCurve::Linear,
        depth: 1.0,
        position: 0.5,
    }
    .admit(SessionFrame::new(at), Some(tempo))
    .expect("replacement envelope")
}

fn stop_resume_session(parts: Vec<DeckPart>) -> SessionFrame {
    parts
        .into_iter()
        .find_map(|part| match part {
            DeckPart::Returned(Returned::Stopped {
                slot: A,
                resume: Some(mark),
            }) => Some(mark.session),
            _ => None,
        })
        .expect("Stopped resume mark")
}

fn assert_replacement_fade_keeps_stop_deadline(
    mixer: &mut TestMixer,
    ends: &mut TestEnds,
    anchors: &[SessionAnchor],
    stop_seq: Seq,
    fade_seq: Seq,
    deadline: i64,
) {
    let rate = anchors[0].sample_rate();
    let epoch = SessionEpoch::new(0);
    let mut cursor = i64::try_from(BLOCK_FRAMES).expect("block");
    let mut fade_applied = false;
    while cursor < deadline - 1 {
        let count = BLOCK_FRAMES.min(usize::try_from(deadline - 1 - cursor).expect("remaining"));
        let block_tempos = active_anchors(anchors, cursor, count);
        let _ = render_with_tempos(mixer, rate, epoch, cursor, count, block_tempos);
        for (seq, outcome, _) in receipts(ends) {
            if seq == fade_seq {
                assert_applied_at(&outcome, 2_000);
                fade_applied = true;
            } else {
                assert_ne!(
                    seq, stop_seq,
                    "Stop must remain pending until frame {deadline}"
                );
            }
        }
        cursor += i64::try_from(count).expect("count");
    }
    assert!(fade_applied, "replacement fade applied");
    assert_eq!(mixer.track(A).expect("track").state(), SlotState::Playing);

    let final_tempos = active_anchors(anchors, deadline - 1, 1);
    let _ = render_with_tempos(mixer, rate, epoch, deadline - 1, 1, final_tempos);
    let mut replies = receipts(ends);
    assert_eq!(replies.len(), 1);
    let (seq, outcome, parts) = replies.pop().expect("Stop reply");
    assert_eq!(seq, stop_seq);
    assert_applied_at(&outcome, 1_000);
    assert_eq!(stop_resume_session(parts), SessionFrame::new(deadline));
    assert_eq!(mixer.track(A).expect("track").state(), SlotState::Stopped);

    let tail_tempos = active_anchors(anchors, deadline, BLOCK_FRAMES);
    let tail = render_with_tempos(mixer, rate, epoch, deadline, BLOCK_FRAMES, tail_tempos);
    assert_eq!(tail, [0.0; BLOCK_FRAMES]);
    assert!(receipts(ends).is_empty());
}

#[kithara::test]
#[case::longer_musical_fade_out(Some(4), FadeDir::Out)]
#[case::longer_musical_fade_in(Some(4), FadeDir::In)]
#[case::seconds_fade_out(None, FadeDir::Out)]
#[case::seconds_fade_in(None, FadeDir::In)]
fn musical_stop_keeps_deadline_when_replacement_fade_overrides_envelope(
    #[case] replacement_bars: Option<u16>,
    #[case] dir: FadeDir,
) {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let (tempo, stop_envelope) = two_bar_admitted(1_000, rate);
    let anchors = [tempo.anchor_at(SessionFrame::new(0))];
    let (mut mixer, mut ends, _packets) = start_playing_slot_a(rate, &anchors);
    let replacement = replacement_envelope(replacement_bars, &tempo, 2_000);

    let stop_seq = send(
        &mut ends,
        When::At(SessionFrame::new(1_000)),
        vec![DeckPart::Stop {
            slot: A,
            fade: Fade::Crossfade(stop_envelope),
        }],
    );
    let fade_seq = send(
        &mut ends,
        When::At(SessionFrame::new(2_000)),
        vec![DeckPart::Fade {
            slot: A,
            envelope: replacement,
            dir,
        }],
    );

    assert_replacement_fade_keeps_stop_deadline(
        &mut mixer, &mut ends, &anchors, stop_seq, fade_seq, 5_000,
    );
}

#[kithara::test]
#[case::after_seconds_fade_out(None, FadeDir::Out)]
#[case::after_seconds_fade_in(None, FadeDir::In)]
#[case::after_longer_musical_fade_out(Some(4), FadeDir::Out)]
#[case::after_longer_musical_fade_in(Some(4), FadeDir::In)]
fn musical_stop_still_tracks_tempo_edit_after_replacement_fade(
    #[case] replacement_bars: Option<u16>,
    #[case] dir: FadeDir,
) {
    let rate = NonZeroU32::new(1_000).expect("rate");
    let (mut tempo, stop_envelope) = two_bar_admitted(1_000, rate);
    let replacement = replacement_envelope(replacement_bars, &tempo, 2_000);
    tempo
        .push(SessionFrame::new(3_000), Tempo::new(60.0).expect("60 bpm"))
        .expect("tempo slowdown");
    let anchors = [
        tempo.anchor_at(SessionFrame::new(0)),
        tempo.anchor_at(SessionFrame::new(3_000)),
    ];
    let (mut mixer, mut ends, _packets) = start_playing_slot_a(rate, &anchors[..1]);

    let stop_seq = send(
        &mut ends,
        When::At(SessionFrame::new(1_000)),
        vec![DeckPart::Stop {
            slot: A,
            fade: Fade::Crossfade(stop_envelope),
        }],
    );
    let fade_seq = send(
        &mut ends,
        When::At(SessionFrame::new(2_000)),
        vec![DeckPart::Fade {
            slot: A,
            envelope: replacement,
            dir,
        }],
    );

    assert_replacement_fade_keeps_stop_deadline(
        &mut mixer, &mut ends, &anchors, stop_seq, fade_seq, 6_995,
    );
}
