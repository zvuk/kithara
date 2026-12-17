#![cfg(not(target_arch = "wasm32"))]

use std::{
    num::{NonZeroU16, NonZeroU32},
    task::Waker,
};

use kithara::{
    dsp::param::{DEFAULT_SETTLE_RATIO, SmootherConfig},
    host::{HostCommand, HostConfig, HostSettings, HostSettingsChange},
    platform::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    },
    play::{
        CrossfadeCurve, CrossfadeEnvelope, CrossfadeLength, CrossfadeSettings, CrossfaderGain,
        DeckControl, DeckMixSettingsChange, DeckMixerConfig, DeckPass, HostedDeck, Outbox,
        PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, TrackReceipt,
    },
    queue::{Queue, QueueCommand, QueueConfig, QueueControl, QueueSettings, Transition},
    signal::SessionFrame,
};
use kithara_command::{Outcome, When};
use kithara_integration_tests::{
    kithara, memory_asset_store,
    offline::{OfflineHostHarness, asset_source},
    waits::wait_for_loader_done,
};
use kithara_render::bridge::{DeckEvent, DeckPart, Fade};
use kithara_test_fixtures::assets;
use kithara_test_utils::bufpool::{TestPools, pools};
use num_traits::AsPrimitive;

#[derive(Default)]
struct Capture {
    started: Option<(SessionFrame, CrossfadeEnvelope)>,
    faded: Vec<SessionFrame>,
    tempo_accepted: bool,
    queued_before_tempo: usize,
    queued_between_tempo_and_start: usize,
}

struct CapturedQueue {
    inner: Queue<TestPools>,
    capture: Arc<Mutex<Capture>>,
}

impl CapturedQueue {
    fn record_queued(&self, before: usize, after: usize) {
        let queued = before.saturating_sub(after);
        if queued == 0 {
            return;
        }
        let mut capture = self.capture.lock();
        if capture.tempo_accepted && capture.started.is_none() {
            capture.queued_between_tempo_and_start += queued;
        } else if !capture.tempo_accepted {
            capture.queued_before_tempo += queued;
        }
    }
}

impl DeckControl for CapturedQueue {
    type Control = QueueControl<TestPools>;

    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

impl HostedDeck<TestPools> for CapturedQueue {
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let before = out.deck_available();
        self.inner.drain(pass, out);
        self.record_queued(before, out.deck_available());
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        match &receipt {
            TrackReceipt::Deck {
                outcome: Outcome::Applied { at, .. },
                batch,
                ..
            } => {
                let mut envelopes = batch.commands.iter().filter_map(|part| match part {
                    DeckPart::Start {
                        fade: Fade::Crossfade(envelope),
                        ..
                    }
                    | DeckPart::Fade { envelope, .. } => Some(*envelope),
                    _ => None,
                });
                if let Some(incoming) = envelopes
                    .next()
                    .filter(|envelope| !envelope.settings().duration.is_zero())
                {
                    assert_eq!(
                        envelopes.next(),
                        Some(incoming),
                        "both voices share one admitted interval"
                    );
                    assert_eq!(envelopes.next(), None);
                    self.capture.lock().started = Some((*at, incoming));
                }
            }
            TrackReceipt::Event(DeckEvent::Faded { at, .. }) => self.capture.lock().faded.push(*at),
            _ => {}
        }
        let before = out.deck_available();
        self.inner.settle(receipt, pass, out);
        self.record_queued(before, out.deck_available());
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        let before = out.deck_available();
        self.inner.tick(pass, out);
        self.record_queued(before, out.deck_available());
    }

    delegate::delegate! {
        to self.inner {
            fn accept_tempo(&mut self, trajectory: &kithara::play::TempoTrajectory);
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara::play::TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut kithara::play::TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<TestPools>>;
            fn resource_prep(&self) -> Option<&ResourcePrep<TestPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }
}

#[kithara::test(tokio, native, timeout(Long))]
#[case::steady_eight_bars(8, None, 768_000, None)]
#[case::two_bars_tempo_ride(2, Some(96_000), 287_760, None)]
#[case::two_bars_mid_block(2, Some(96_037), 287_723, None)]
#[case::five_seconds(0, Some(96_000), 240_000, None)]
#[case::tempo_before_start(2, Some(-2_400), 384_000, None)]
#[case::two_bars_dj_crossfader(2, Some(96_000), 287_760, Some(0.5))]
async fn queue_crossfade_follows_the_authored_duration(
    #[case] bars: u16,
    #[case] tempo_at: Option<i32>,
    #[case] end: usize,
    #[case] dj_crossfader: Option<f32>,
) {
    let mut takes = Vec::new();
    for block in [509, 1021] {
        let pool = pools();
        let host = OfflineHostHarness::new(
            HostConfig::offline(pool.clone())
                .max_block_frames(
                    NonZeroU32::new(u32::try_from(block).expect("block"))
                        .expect("maximum callback"),
                )
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(48_000).expect("rate"))
                        .build(),
                )
                .build(),
        )
        .await
        .expect("offline Host");
        let settings = CrossfadeSettings {
            duration: NonZeroU16::new(bars)
                .map_or(CrossfadeLength::Seconds(5.0), CrossfadeLength::Bars),
            curve: CrossfadeCurve::Linear,
            depth: 1.0,
            position: 0.5,
        };
        let queue = Queue::new(
            QueueConfig::builder()
                .preload_lead(Duration::from_secs(30))
                .store(memory_asset_store())
                .prep(
                    ResourcePrep::builder()
                        .worker(PlayWorker::new(PlayWorkerConfig::builder(pool).build()))
                        .block_on_underrun(true)
                        .build(),
                )
                .mixer(
                    DeckMixerConfig::builder()
                        .eq_bands(0)
                        .declick(SmootherConfig {
                            smooth_seconds: 0.0,
                            ..Default::default()
                        })
                        .build(),
                )
                .settings(QueueSettings::builder().crossfade(settings).build())
                .build(),
        );
        let capture = Arc::new(Mutex::new(Capture::default()));
        let member = host
            .insert(CapturedQueue {
                inner: queue,
                capture: capture.clone(),
            })
            .await
            .expect("deck");
        let control = member.control().clone();
        let first = host
            .run(move || {
                let first = control
                    .append(asset_source(
                        &assets::fixed_constant_wav_render_half_2880000(),
                    ))
                    .expect("outgoing");
                control.select(first, Transition::None).expect("select");
                control.play();
                first
            })
            .await;
        wait_for_loader_done(member.control(), first, Duration::from_secs(30))
            .await
            .expect("outgoing ready");
        host.render(4_096).await;
        let base = usize::try_from(host.position()).expect("cursor");
        let start = base + 8_192 + 37;
        let control = member.control().clone();
        let second = host
            .run(move || {
                control
                    .append(asset_source(
                        &assets::fixed_constant_wav_render_quarter_2880000(),
                    ))
                    .expect("incoming")
            })
            .await;
        wait_for_loader_done(member.control(), second, Duration::from_secs(30))
            .await
            .expect("incoming ready");
        let control = member.control().clone();
        host.run(move || {
            control
                .post(QueueCommand::Next {
                    transition: Transition::Crossfade,
                    at: When::At(SessionFrame::new(start.as_())),
                })
                .expect("post next")
                .wait_until(Instant::now() + Duration::from_secs(30))
                .ok()
                .expect("admission answers")
                .expect("timed next admitted");
        })
        .await;

        if let Some(offset) = tempo_at {
            host.send(HostCommand::Configure(
                HostSettingsChange::Tempo(kithara::sync::Tempo::new(60.0).expect("tempo")),
                When::At(SessionFrame::new(
                    i64::try_from(start).expect("start") + i64::from(offset),
                )),
            ))
            .await
            .expect("tempo admitted");
        }
        if let Some(level) = dj_crossfader {
            let control = member.control().clone();
            let gain = CrossfaderGain::checked(level).expect("gain");
            let mix_at = i64::try_from(start + 24_000).expect("mix frame");
            host.run(move || {
                control.mix(
                    When::At(SessionFrame::new(mix_at)),
                    DeckMixSettingsChange::Crossfader(gain),
                )
            })
            .await
            .expect("crossfader admitted");
        }
        let first_leg = (start + 1_024 - base).div_ceil(block) * block;
        let mut take = host.render(first_leg).await;
        let control = member.control().clone();
        host.run(move || {
            control.set_crossfade_settings(CrossfadeSettings {
                duration: CrossfadeLength::Seconds(0.0),
                ..settings
            })
        })
        .await
        .expect("edit future defaults");
        let target = start + end + 257;
        let cursor = usize::try_from(host.position()).expect("cursor");
        if cursor < target {
            take.extend(host.render(target - cursor).await);
        }
        let captured = capture.lock();
        let (actual_start, envelope) = captured.started.expect("real grouped transition applied");
        assert_eq!(
            actual_start,
            SessionFrame::new(i64::try_from(start).expect("start frame"))
        );
        assert_eq!(
            envelope.settings(),
            settings,
            "later settings do not rebuild the sounding profile"
        );
        if let Some((first, last)) = envelope.beats() {
            assert_eq!(f64::from(last) - f64::from(first), f64::from(bars) * 4.0);
        }
        assert_eq!(captured.faded, [SessionFrame::new((start + end).as_())]);
        drop(captured);
        let offset = start - base;
        let pcm = take[offset * 2..(offset + end + 128) * 2].to_vec();
        verify_crossfade_pcm(&pcm, bars, tempo_at, end, dj_crossfader);
        takes.push(pcm);
        drop(member);
        host.close().await;
    }
    if dj_crossfader.is_none() {
        assert_eq!(
            takes[0], takes[1],
            "callback partitions preserve the same PCM"
        );
    } else {
        assert_eq!(
            takes[0][..24_000 * 2],
            takes[1][..24_000 * 2],
            "pre-crossfader PCM is partition-invariant"
        );
        for (index, (&a, &b)) in takes[0][24_000 * 2..36_000 * 2]
            .iter()
            .zip(&takes[1][24_000 * 2..36_000 * 2])
            .enumerate()
        {
            assert!(
                (a - b).abs() <= DEFAULT_SETTLE_RATIO * 0.5,
                "crossfader ramp sample {index} differed by more than settle tolerance: {a} vs {b}"
            );
        }
        assert_eq!(
            takes[0][36_000 * 2..],
            takes[1][36_000 * 2..],
            "settled-crossfader PCM is partition-invariant"
        );
    }
}

fn verify_crossfade_pcm(
    pcm: &[f32],
    bars: u16,
    tempo_at: Option<i32>,
    end: usize,
    dj_crossfader: Option<f32>,
) {
    let beat_at = |frame: f64| match tempo_at {
        Some(at) if frame > f64::from(at) => {
            let at = f64::from(at);
            let elapsed = (frame - at) / 48_000.0;
            at * 2.0 / 48_000.0 + elapsed + 0.005 * (1.0 - (-elapsed / 0.005).exp())
        }
        _ => frame * 2.0 / 48_000.0,
    };
    if bars > 0 {
        let admitted = f64::from(bars) * 4.0;
        let beat = |frame: f64| beat_at(frame) - beat_at(0.0);
        let end_frame: f64 = end.as_();
        let before_end = beat(end_frame - 1.0);
        let at_end = beat(end_frame);
        assert!(
            before_end < admitted - 1.0e-9,
            "frame {}: beat {before_end} is not strictly before admitted length {admitted}",
            end - 1
        );
        assert!(
            at_end >= admitted - 1.0e-9,
            "frame {end}: beat {at_end} has not reached admitted length {admitted}"
        );
    }
    for (frame, stereo) in pcm.as_chunks::<2>().0.iter().enumerate() {
        let t: f64 = frame.as_();
        let beat = beat_at(t) - beat_at(0.0);
        let progress = if bars == 0 {
            t / 239_999.0
        } else {
            beat / (f64::from(bars) * 4.0)
        }
        .clamp(0.0, 1.0);
        let expected = 0.5 * (1.0 - progress) + 0.25 * progress;
        let sample = f64::from(stereo[0]);
        match dj_crossfader {
            None => assert!(
                (sample - expected).abs() < 5.0e-5,
                "frame {frame}: {} != {expected}",
                stereo[0]
            ),
            Some(level) => {
                let scaled = f64::from(level) * expected;
                if frame < 24_000 {
                    assert!(
                        (sample - expected).abs() < 5.0e-5,
                        "frame {frame}: {} != {expected}",
                        stereo[0]
                    );
                } else if frame < 36_000 {
                    assert!(
                        sample >= scaled - 5.0e-5 && sample <= expected + 5.0e-5,
                        "frame {frame}: {} outside [{scaled}, {expected}]",
                        stereo[0]
                    );
                } else {
                    assert!(
                        (sample - scaled).abs() < 5.0e-5,
                        "frame {frame}: {} != {scaled}",
                        stereo[0]
                    );
                }
            }
        }
        assert_eq!(stereo[0], stereo[1]);
    }
}

#[kithara::test(tokio, native, timeout(Long))]
async fn pending_fade_batch_rebases_on_pre_start_tempo_edit_and_keeps_interval_once_started() {
    let mut takes = Vec::new();
    let fade_frames = 240_120;
    for block in [509, 1021] {
        let pool = pools();
        let host = OfflineHostHarness::new(
            HostConfig::offline(pool.clone())
                .max_block_frames(
                    NonZeroU32::new(u32::try_from(block).expect("block"))
                        .expect("maximum callback"),
                )
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(48_000).expect("rate"))
                        .build(),
                )
                .build(),
        )
        .await
        .expect("offline Host");
        let settings = CrossfadeSettings {
            curve: CrossfadeCurve::Linear,
            depth: 1.0,
            duration: CrossfadeLength::Bars(NonZeroU16::new(2).expect("bars")),
            position: 0.5,
        };
        let queue = Queue::new(
            QueueConfig::builder()
                .preload_lead(Duration::from_secs(30))
                .store(memory_asset_store())
                .prep(
                    ResourcePrep::builder()
                        .worker(PlayWorker::new(PlayWorkerConfig::builder(pool).build()))
                        .block_on_underrun(true)
                        .build(),
                )
                .mixer(
                    DeckMixerConfig::builder()
                        .eq_bands(0)
                        .declick(SmootherConfig {
                            smooth_seconds: 0.0,
                            ..SmootherConfig::default()
                        })
                        .build(),
                )
                .settings(QueueSettings::builder().crossfade(settings).build())
                .build(),
        );
        let capture = Arc::new(Mutex::new(Capture::default()));
        let member = host
            .insert(CapturedQueue {
                inner: queue,
                capture: capture.clone(),
            })
            .await
            .expect("deck");
        let control = member.control().clone();
        let first = host
            .run(move || {
                let first = control
                    .append(asset_source(
                        &assets::fixed_constant_wav_render_half_2880000(),
                    ))
                    .expect("outgoing");
                control.select(first, Transition::None).expect("select");
                control.play();
                first
            })
            .await;
        wait_for_loader_done(member.control(), first, Duration::from_secs(30))
            .await
            .expect("outgoing ready");
        host.render(4_096).await;

        let control = member.control().clone();
        let second = host
            .run(move || {
                control
                    .append(asset_source(
                        &assets::fixed_constant_wav_render_quarter_2880000(),
                    ))
                    .expect("incoming")
            })
            .await;
        wait_for_loader_done(member.control(), second, Duration::from_secs(30))
            .await
            .expect("incoming ready");
        host.render(1_024).await;

        let base = usize::try_from(host.position()).expect("cursor");
        let start = base + 48_000 + 37;
        let pre_tempo = start - 24_000;
        let mid_tempo = start + 96_000;
        capture.lock().queued_before_tempo = 0;

        let control = member.control().clone();
        host.run(move || {
            control
                .post(QueueCommand::Next {
                    transition: Transition::Crossfade,
                    at: When::At(SessionFrame::new(start.as_())),
                })
                .expect("post next")
                .wait_until(Instant::now() + Duration::from_secs(30))
                .ok()
                .expect("admission answers")
                .expect("timed next admitted");
        })
        .await;
        // Let the queue submit the native fade batch while still well before pre_tempo.
        host.render(block).await;
        host.render(block).await;
        assert!(
            usize::try_from(host.position()).expect("cursor") < pre_tempo,
            "tempo edit remains strictly before start after queuing the fade batch"
        );
        {
            let mut captured = capture.lock();
            assert!(
                captured.queued_before_tempo > 0,
                "native fade batch must be queued before accepting the tempo edit"
            );
            assert!(
                captured.started.is_none(),
                "native fade batch must remain pending on RT when tempo is admitted"
            );
            captured.tempo_accepted = true;
        }

        host.send(HostCommand::Configure(
            HostSettingsChange::Tempo(kithara::sync::Tempo::new(60.0).expect("60 bpm")),
            When::At(SessionFrame::new(pre_tempo.as_())),
        ))
        .await
        .expect("pre-start tempo admitted");
        host.send(HostCommand::Configure(
            HostSettingsChange::Tempo(kithara::sync::Tempo::DEFAULT),
            When::At(SessionFrame::new(mid_tempo.as_())),
        ))
        .await
        .expect("mid-fade tempo admitted");

        let mut take = Vec::new();
        let take_start = usize::try_from(host.position()).expect("cursor");
        let target = start + fade_frames + 257;
        while usize::try_from(host.position()).expect("cursor") < target {
            let chunk = block.min(target - usize::try_from(host.position()).expect("cursor"));
            take.extend(host.render(chunk).await);
        }

        let captured = capture.lock();
        assert_eq!(
            captured.queued_between_tempo_and_start, 0,
            "queue must not re-send the fade batch after the pre-start tempo edit"
        );
        let (actual_start, envelope) = captured.started.expect("native fade batch applied");
        assert_eq!(
            actual_start,
            SessionFrame::new(i64::try_from(start).expect("start frame"))
        );
        let (beat_start, beat_end) = envelope.beats().expect("musical interval");
        assert!((f64::from(beat_end) - f64::from(beat_start) - 8.0).abs() < 1.0e-12);
        assert_eq!(
            captured.faded,
            [SessionFrame::new((start + fade_frames).as_())]
        );
        drop(captured);

        let offset = start - take_start;
        let pcm = take[offset * 2..(offset + fade_frames + 128) * 2].to_vec();
        verify_rebased_crossfade_pcm(&pcm);
        takes.push(pcm);
        drop(member);
        host.close().await;
    }
    assert_eq!(
        takes[0], takes[1],
        "callback partitions preserve identical rebased PCM"
    );
}

fn verify_rebased_crossfade_pcm(pcm: &[f32]) {
    let beat_since_start = |frame: f64| {
        if frame <= 96_000.0 {
            frame / 48_000.0
        } else {
            let elapsed = (frame - 96_000.0) / 48_000.0;
            2.0 + 2.0 * elapsed - 0.005 * (1.0 - (-elapsed / 0.005).exp())
        }
    };
    for (frame, stereo) in pcm.as_chunks::<2>().0.iter().enumerate() {
        let progress = (beat_since_start(frame.as_()) / 8.0).clamp(0.0, 1.0);
        let expected = 0.5 * (1.0 - progress) + 0.25 * progress;
        let sample = f64::from(stereo[0]);
        assert!(
            (sample - expected).abs() < 5.0e-5,
            "frame {frame}: {} != {expected}",
            stereo[0]
        );
        assert_eq!(stereo[0], stereo[1]);
    }
}
