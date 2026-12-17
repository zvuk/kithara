//! A deck renders on the audio thread, which must never allocate: each block measured here
//! renders inside `assert_no_alloc`, so an allocation on the render path aborts the test.
#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use firewheel::{
    clock::InstantSamples,
    dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
    log::{RealtimeLoggerConfig, realtime_logger},
    mask::{ConnectedMask, ConstantMask, SilenceMask},
    node::{
        AudioNodeProcessor, NUM_SCRATCH_BUFFERS, ProcBuffers, ProcExtra, ProcInfo, ProcStore,
        StreamStatus,
    },
};
use kithara_assets::AssetStore;
use kithara_audio::AudioObserverSlot;
use kithara_command::{
    Batch, ChannelConfig, LevelInbox, Port, ScopeId, ScopedConfig, ScopedInbox, ScopedReceipt,
    ScopedSender, When, scoped_channel,
};
use kithara_platform::time::Duration;
use kithara_play::{
    CrossfadeSettings, CurveShape, DeckParameter, DeckProgram, ParameterKnot, PlayWorker,
    PlayWorkerConfig, ResourceConfig, ResourceLoad, ResourceSrc, TrackSettings,
};
use kithara_render::{
    Open, PcmPacket,
    bridge::{DeckPart, DeckProtocol, Fade, FadeDir, Returned, SessionInbox, Slot},
    mock::{PacketRing, chunk},
    rt::{
        DeckMixer, DeckMixerConfig, MixerInputs, StreamShape, install_render_context,
        publish_render_context,
    },
};
use kithara_signal::{AudioSpec, OutputContext, SegmentId, SessionEpoch, SessionFrame};
use kithara_test_fixtures::assets;
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    kithara,
};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

const SAMPLE_RATE: NonZeroU32 = NonZeroU32::MIN.saturating_add(47_999);

fn send(ring: &mut ScopedSender<DeckProtocol, DeckProtocol>, scope: ScopeId, part: DeckPart) {
    ring.scope(scope)
        .expect("live deck scope")
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![part],
            },
        )
        .expect("the deck channel has room");
}

struct TestSessionInbox(ScopedInbox<DeckProtocol, DeckProtocol>);

impl SessionInbox for TestSessionInbox {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> {
        self.0.scope(id)
    }
}

#[kithara::test(tokio, timeout(Long))]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
#[case::manual(false)]
#[case::all_bands(true)]
async fn a_deck_attaches_fades_and_retires_without_allocating(#[case] programs: bool) {
    const BLOCK: NonZeroU32 = NonZeroU32::MIN.saturating_add(127);
    const ABSENT_FADES: usize = 4;

    let (mut ring, inbox) = scoped_channel(
        ScopedConfig::builder()
            .scope(ChannelConfig::builder().targets(ABSENT_FADES + 2).build())
            .build(),
    );
    let shape = StreamShape {
        sample_rate: SAMPLE_RATE,
        max_block_frames: BLOCK,
    };
    let config = DeckMixerConfig::builder()
        .slots(NonZeroUsize::new(ABSENT_FADES + 2).expect("held and absent slots"))
        .build();
    let scope = ring.open(config.slots().get()).expect("deck scope");
    let (mut ends, inputs) = MixerInputs::new(scope, config, Vec::new());
    let mut deck =
        DeckMixer::<TestSessionInbox>::new(inputs, shape, &pools()).expect("mixer pools");
    let settings = CrossfadeSettings::default();
    let dir = TestTempDir::new();
    let path = dir.path().join("held.wav");
    std::fs::write(
        &path,
        assets::fixed_constant_wav_render_half_2880000().bytes(),
    )
    .expect("prepared float WAV");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let load: ResourceLoad = kithara_play::ResourcePrep::builder()
        .worker(worker.clone())
        .build()
        .prepare(
            ResourceConfig::<TestPools>::for_src(ResourceSrc::Path(path))
                .store(AssetStore::builder(pools()).build())
                .host_sample_rate(SAMPLE_RATE)
                .build(),
            &kithara_play::SessionOutputView::new(SAMPLE_RATE).get(),
            Box::new(AudioObserverSlot::default().relay()),
        )
        .expect("prepared source load")
        .1;
    let (_sender, lane_inbox) = worker.lane_channel();
    let (opened, mut lane, _latency) = {
        // WHY: Disk preparation runs on a real worker, outside the virtual scheduler.
        let _real_io = kithara_platform::flash::real_io();
        hang_tick!("allocation fixture awaits its source open".to_owned());
        kithara_platform::time::timeout(
            __hang_detector.remaining(),
            load.open(
                Duration::ZERO,
                TrackSettings::default().lane_start(),
                lane_inbox,
            ),
        )
        .await
        .expect("allocation fixture opens within the watchdog budget")
        .expect("URI source opens")
    };
    if programs {
        kithara_play::mock::preload_lane(&mut lane)
            .await
            .expect("PCM preloaded before allocation measurement");
    }
    hang_reset!();
    let held = Slot::new(0);
    let mut store = ProcStore::with_capacity(2);
    assert!(
        store.insert(TestSessionInbox(inbox)).is_ok(),
        "session inbox slot"
    );
    install_render_context(&mut store, 65).expect("host render context slot");
    let (logger, _logs) = realtime_logger(RealtimeLoggerConfig::default());
    let mut extra = ProcExtra {
        logger,
        store,
        scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(
            usize::try_from(BLOCK.get()).expect("block"),
        ),
        declick_values: DeclickValues::new(BLOCK),
    };
    let mut info = ProcInfo {
        sample_rate: SAMPLE_RATE,
        frames: usize::try_from(BLOCK.get()).expect("block"),
        in_silence_mask: SilenceMask::default(),
        out_silence_mask: SilenceMask::default(),
        in_constant_mask: ConstantMask::default(),
        out_constant_mask: ConstantMask::default(),
        in_connected_mask: ConnectedMask::default(),
        out_connected_mask: ConnectedMask::default(),
        total_cpu_seconds_recip: 1.0,
        process_to_playback_delay: None,
        did_just_unbypass: false,
        last_marker_instant: InstantSamples(0),
        sample_rate_recip: f64::from(SAMPLE_RATE.get()).recip(),
        clock_samples: InstantSamples(0),
        duration_since_stream_start: Duration::ZERO,
        stream_status: StreamStatus::empty(),
        dropped_frames: 0,
    };
    publish_render_context(
        &mut extra.store,
        OutputContext::new(
            SessionFrame::new(0)..SessionFrame::new(i64::from(BLOCK.get())),
            SAMPLE_RATE,
            SessionEpoch::new(0),
            None,
        )
        .expect("output block"),
        &[],
    )
    .expect("publish host context");

    let frames = usize::try_from(BLOCK.get()).expect("a block fits in memory");
    let mut out_l = vec![0.0f32; frames];
    let mut out_r = vec![0.0f32; frames];
    let render = |deck: &mut DeckMixer<TestSessionInbox>,
                  info: &ProcInfo,
                  extra: &mut ProcExtra,
                  mut outputs: [&mut [f32]; 2]| {
        let inputs: [&[f32]; 0] = [];
        let buffers = ProcBuffers {
            inputs: &inputs,
            outputs: &mut outputs,
        };
        extra
            .store
            .try_get_mut::<TestSessionInbox>()
            .expect("session inbox")
            .0
            .drain();
        let _ = deck.process(info, buffers, extra);
    };

    send(
        &mut ring,
        scope,
        DeckPart::Attach {
            item_id: kithara_events::TrackId::allocate(),
            slot: held,
            pcm: opened.pcm,
            segment: SegmentId::FIRST,
        },
    );
    send(
        &mut ring,
        scope,
        DeckPart::Start {
            slot: held,
            fade: Fade::Crossfade(kithara_render::mock::envelope(settings)),
        },
    );
    ring.publish().expect("publish loaded deck");
    let dispatch = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    tracing::dispatcher::with_default(&dispatch, || {
        assert_no_alloc(|| render(&mut deck, &info, &mut extra, [&mut out_l, &mut out_r]));
    });

    send(
        &mut ring,
        scope,
        DeckPart::Start {
            slot: Slot::new(1),
            fade: Fade::Crossfade(kithara_render::mock::envelope(settings)),
        },
    );
    for index in 0..ABSENT_FADES {
        send(
            &mut ring,
            scope,
            DeckPart::Fade {
                slot: Slot::new(u16::try_from(index + 2).expect("fixture slot fits u16")),
                envelope: kithara_render::mock::envelope(settings),
                dir: FadeDir::Out,
            },
        );
    }
    if programs {
        let snapshot = ends.snapshot.read();
        let layout = snapshot.eq.layout().expect("observed EQ layout");
        let first = SessionFrame::new(i64::from(BLOCK.get()));
        let last = SessionFrame::new(i64::from(BLOCK.get()) * 3);
        for band in 0..config.eq_bands() {
            let program = DeckProgram::new(
                DeckParameter::EqBand { band, layout },
                vec![
                    ParameterKnot::new(first, 0.0, CurveShape::LINEAR).expect("start"),
                    ParameterKnot::new(last, -6.0, CurveShape::HOLD).expect("end"),
                ],
            )
            .expect("prepared band program");
            send(
                &mut ring,
                scope,
                DeckPart::Program {
                    epoch: snapshot.epoch.expect("live output axis"),
                    authority: snapshot.eq.authority(band),
                    program,
                },
            );
        }
    }
    ring.publish().expect("publish absent-track fades");
    info.clock_samples = InstantSamples(i64::from(BLOCK.get()));
    info.duration_since_stream_start =
        Duration::from_secs_f64(f64::from(BLOCK.get()) / f64::from(SAMPLE_RATE.get()));
    publish_render_context(
        &mut extra.store,
        OutputContext::new(
            SessionFrame::new(i64::from(BLOCK.get()))
                ..SessionFrame::new(i64::from(BLOCK.get()) * 2),
            SAMPLE_RATE,
            SessionEpoch::new(0),
            None,
        )
        .expect("next output block"),
        &[],
    )
    .expect("publish next host context");
    tracing::dispatcher::with_default(&dispatch, || {
        assert_no_alloc(|| render(&mut deck, &info, &mut extra, [&mut out_l, &mut out_r]));
    });
    if programs {
        let snapshot = ends.snapshot.read();
        for band in 0..config.eq_bands() {
            assert!(snapshot.eq.program(band).is_some(), "active band");
            assert_ne!(snapshot.eq.gain(band), Some(kithara_play::GainDb::DEFAULT));
        }
        assert!(out_l.iter().any(|sample| *sample != 0.0), "measured PCM");
    }
    while ring.receipt().is_some() {}

    let spec = AudioSpec::stereo(SAMPLE_RATE);
    let mut packets = PacketRing::new(spec, Duration::from_secs(1), 1);
    let mut receiver = Box::new(packets.receiver.take().expect("receiver"));
    receiver
        .recycle(PcmPacket::Chunk(Box::new(chunk(
            spec,
            SegmentId::FIRST,
            0,
            0,
            &[0.25, -0.25],
        ))))
        .expect("fill the reverse ring");
    let packet = Box::new(chunk(spec, SegmentId::FIRST, 0, 0, &vec![0.5; frames * 2]));
    let packet_ptr = std::ptr::from_ref(packet.as_ref());
    let receiver_ptr = std::ptr::from_ref(receiver.as_ref());
    packets.push(PcmPacket::Chunk(packet));
    for (index, commands) in [
        vec![DeckPart::Detach { slot: held }],
        vec![
            DeckPart::Attach {
                item_id: kithara_events::TrackId::allocate(),
                slot: held,
                pcm: receiver,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: held,
                fade: Fade::Declick,
            },
        ],
        vec![DeckPart::Detach { slot: held }],
    ]
    .into_iter()
    .enumerate()
    {
        for command in commands {
            send(&mut ring, scope, command);
        }
        ring.publish().expect("publish PCM transfer");
        info.clock_samples.0 += i64::from(BLOCK.get());
        let start = info.clock_samples.0;
        publish_render_context(
            &mut extra.store,
            OutputContext::new(
                SessionFrame::new(start)..SessionFrame::new(start + i64::from(BLOCK.get())),
                SAMPLE_RATE,
                SessionEpoch::new(0),
                None,
            )
            .expect("transfer block"),
            &[],
        )
        .expect("publish transfer context");
        tracing::dispatcher::with_default(&dispatch, || {
            assert_no_alloc(|| render(&mut deck, &info, &mut extra, [&mut out_l, &mut out_r]));
        });
        let mut returned = false;
        while let Some(receipt) = ring.receipt() {
            let ScopedReceipt::Scope(_, receipt) = receipt else {
                panic!("deck receipt");
            };
            if index == 2 {
                let [
                    DeckPart::Returned(Returned::Pcm {
                        slot,
                        pcm,
                        packet: Some(PcmPacket::Chunk(packet)),
                    }),
                ] = receipt.batch().commands.as_slice()
                else {
                    panic!("detach must return its held PCM packet");
                };
                assert_eq!(*slot, held);
                assert!(std::ptr::eq(pcm.as_ref(), receiver_ptr));
                assert!(std::ptr::eq(packet.as_ref(), packet_ptr));
                returned = true;
            }
        }
        if index == 2 {
            assert!(returned, "retirement completes with a full reverse ring");
        }
    }
    assert!(
        packets.returned().is_some(),
        "the reverse entry stayed owned"
    );
}
