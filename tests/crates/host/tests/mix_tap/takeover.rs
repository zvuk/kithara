use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    command::When,
    dsp::param::{
        DEFAULT_GAIN_SPAN, SmoothedParam, SmoothedParam64, SmootherConfig, SmoothingFilter,
        SmoothingFilterCoeff,
    },
    effects::{
        FxParamChange,
        eq::{EqConfig, generate_log_spaced_bands},
    },
    host::{HostOwned, HostSettingsControl},
    platform::{
        sync::{Arc, Mutex},
        tokio::sync::{mpsc::UnboundedSender, oneshot},
    },
    play::{
        CrossfaderGain, CurveShape, DeckEqChange, DeckFxChange, DeckMixSettingsChange,
        DeckMixerConfig,
        DeckParameter::{self, Crossfader, Trim as InputTrim, Volume},
        DeckProgram, DeckSnapshot, EqBandConfig,
        FxSlotAddress::Rack,
        FxSlotChange, FxTarget, GainDb, ParameterKnot, PlayError, ProgramVerdict, RouteKnob,
        SlotGainProgram, Trim,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueError, Transition},
    signal::{FaderValue, SessionFrame},
    warp::WarpConfig,
};
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    memory_asset_store,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, append_source_loaded, asset_source, host::ObservedDeck,
    },
};
use kithara_test_fixtures::assets;
use num_traits::ToPrimitive;

use super::{
    cases::{SAMPLE_RATE, load_source},
    filter_programs::{bits, control_glide, frame, point},
};
use crate::{
    fx_programs::{EqInbox, EqRequest, ProgramReceipts},
    send_fx::SlotScale,
};

const CH: usize = 2;
const IN: f32 = 0.5;
const WARM: usize = 4096;
const FIRST: u64 = 128;
const TAKE: u64 = 37;
const GLIDE: usize = 3072;

fn rate() -> NonZeroU32 {
    NonZeroU32::new(SAMPLE_RATE).expect("rate")
}

fn program(parameter: DeckParameter, knots: Vec<ParameterKnot>) -> DeckProgram {
    DeckProgram::new(parameter, knots).expect("program")
}

fn shape() -> CurveShape {
    CurveShape::cubic(0.0, 1.0).expect("S")
}

fn at_curve(at: u64, start: u64, frames: u64, left: f64, right: f64, shape: CurveShape) -> f64 {
    if at < start {
        left
    } else if at >= start + frames {
        right
    } else {
        let mut t = [f64::from(u32::try_from(at - start).expect("t"))
            / f64::from(u32::try_from(frames).expect("n"))];
        shape.process(&mut t, [left, right]);
        t[0]
    }
}

fn cubic(at: u64, start: u64, frames: u64, left: f64, right: f64) -> f64 {
    at_curve(at, start, frames, left, right, shape())
}

fn narrow(value: f64) -> f32 {
    value.to_f32().expect("f32")
}

fn sweep(
    parameter: DeckParameter,
    first: u64,
    length: u64,
    from: f64,
    to: f64,
    curve: CurveShape,
) -> DeckProgram {
    let last = point(first + length, to, CurveShape::HOLD);
    program(parameter, vec![point(first, from, curve), last])
}

fn check_pcm(take: &[f32], start: u64, exact: bool, mut sample: impl FnMut(u64) -> f32) {
    assert_eq!(take.len() % CH, 0);
    for (i, pair) in take.as_chunks::<CH>().0.iter().enumerate() {
        let expected = sample(start + u64::try_from(i).expect("frame"));
        for &actual in pair {
            if exact {
                assert_eq!(actual.to_bits(), expected.to_bits(), "frame {i}");
            } else {
                assert!(
                    (actual - expected).abs() <= 1e-6,
                    "frame {i}: {actual} vs {expected}"
                );
            }
        }
    }
}

fn steady(take: &[f32], level: f32) {
    assert!(
        take[take.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == level.to_bits())
    );
}

fn options(callback: usize, layout: Option<Vec<EqBandConfig>>) -> OfflinePlayerOptions {
    OfflinePlayerOptions::builder()
        .block_on_underrun(true)
        .output_block_frames(NonZeroU32::new(u32::try_from(callback).expect("cb")).expect("nz"))
        .warp(
            WarpConfig::builder()
                .render_quantum_frames(NonZeroUsize::new(callback).expect("q"))
                .build(),
        )
        .maybe_eq_layout(layout)
        .build()
}

async fn render_take(
    harness: &OfflinePlayer,
    frames: usize,
    callback: usize,
    tick: Option<&QueueControl<TestPools>>,
) -> Vec<f32> {
    let mut take = Vec::with_capacity(frames * CH);
    for offset in (0..frames).step_by(callback) {
        take.extend(harness.render(callback.min(frames - offset)).await);
        if let Some(control) = tick {
            harness
                .run(control, QueueControl::tick)
                .await
                .expect("tick");
        }
    }
    take
}

async fn load(h: OfflinePlayer) -> OfflinePlayer {
    load_source(
        h,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await
}

async fn prepared(callback: usize) -> OfflinePlayer {
    let options = options(callback, Some(Vec::new()));
    let h = load(OfflinePlayer::with_sample_rate(options, SAMPLE_RATE).await).await;
    steady(&render_take(&h, WARM, callback, None).await, IN);
    assert_eq!(h.deck_snapshot().at, frame(h.host().position()));
    h
}

async fn schedule(h: &OfflinePlayer, programs: Vec<DeckProgram>) {
    h.with_queue(move |q| q.deck_programs(programs))
        .await
        .expect("programs");
}

async fn capture(
    h: &OfflinePlayer,
    callback: usize,
    span: usize,
    takeover: u64,
    late_offset: i64,
    write: impl Fn(&QueueControl<TestPools>, SessionFrame) -> Result<(), QueueError>
    + Copy
    + Send
    + 'static,
) -> (Vec<f32>, DeckSnapshot) {
    let prefix = usize::try_from(FIRST + 8).expect("prefix");
    let mut pcm = render_take(h, prefix, callback, None).await;
    let before = h.deck_snapshot();
    let late = SessionFrame::new(i64::from(before.at) + late_offset);
    let refused = h.with_queue(move |q| write(q, late)).await;
    assert!(matches!(refused, Err(QueueError::Play(PlayError::Late))));
    assert_eq!(h.deck_snapshot(), before);
    h.with_queue(move |q| write(q, frame(takeover)))
        .await
        .expect("takeover");
    pcm.extend(render_take(h, span + GLIDE - 8, callback, None).await);
    assert_eq!(h.metrics().underruns(), 0);
    (pcm, before)
}

fn gain_of(channel: DeckParameter, value: f32) -> f32 {
    if channel == Volume {
        value * value
    } else {
        value
    }
}

fn step_f32(control: &mut SmoothedParam) -> f32 {
    if control.has_settled() {
        control.target_value()
    } else {
        let sample = control.next_smoothed();
        control.settle();
        sample
    }
}

async fn channel_take(channel: DeckParameter, callback: usize) -> Vec<f32> {
    let h = prepared(callback).await;
    let start = h.host().position();
    let first = start + FIRST;
    let takeover = first + TAKE;
    let native = |at| cubic(at, first, 128, 0.75, 0.5);
    let origin = native(takeover);
    assert_ne!(origin.to_bits(), 0.75_f64.to_bits());
    assert_ne!(origin.to_bits(), native(takeover - 1).to_bits());
    let points = vec![
        point(first, 0.75, shape()),
        point(first + 128, 0.5, shape()),
        point(first + 256, 0.25, CurveShape::HOLD),
    ];
    schedule(&h, vec![program(channel, points)]).await;
    let (take, before) = capture(&h, callback, 256, takeover, -1, move |q, at| {
        let change = match channel {
            InputTrim => DeckMixSettingsChange::Trim(Trim::checked(0.875).expect("trim")),
            Volume => DeckMixSettingsChange::Volume(FaderValue::checked(0.875).expect("volume")),
            Crossfader => {
                DeckMixSettingsChange::Crossfader(CrossfaderGain::checked(0.875).expect("cross"))
            }
            _ => unreachable!("channel case"),
        };
        q.mix(When::At(at), change).map(drop)
    })
    .await;
    assert!(
        before
            .parameter(channel)
            .expect("channel")
            .program()
            .is_some()
    );
    let smoother = |value| {
        let gain = gain_of(channel, narrow(value));
        let mut glide = SmoothedParam::new(gain, 1.0, SmootherConfig::default(), rate());
        glide.set_value(gain_of(channel, 0.875));
        glide
    };
    let sample = take[usize::try_from(takeover - start).expect("frame") * CH];
    for wrong in [0.75, native(takeover - 1)] {
        assert_ne!(
            sample.to_bits(),
            (IN * step_f32(&mut smoother(wrong))).to_bits()
        );
    }
    let mut glide = smoother(origin);
    check_pcm(&take, start, true, |at| {
        IN * if at < first {
            1.0
        } else if at < takeover {
            gain_of(channel, narrow(native(at)))
        } else {
            step_f32(&mut glide)
        }
    });
    let field = h.deck_snapshot().parameter(channel).expect("channel");
    assert_eq!((field.program(), field.authority().is_some()), (None, true));
    h.close().await;
    take
}

type HostedFixture = (
    HostOwned<ObservedDeck<EqInbox>>,
    Arc<Mutex<DeckSnapshot>>,
    UnboundedSender<EqRequest>,
    ProgramReceipts,
    QueueControl<TestPools>,
);

async fn hosted(harness: &OfflinePlayer, bands: usize, callback: usize) -> HostedFixture {
    let queue = Queue::new(
        QueueConfig::builder()
            .store(memory_asset_store())
            .prep(harness.resource_prep().clone())
            .mixer(DeckMixerConfig::builder().eq_bands(bands).build())
            .build(),
    );
    let (inbox, commands, receipts) = EqInbox::new(queue);
    let (member, snapshot) = harness.host().insert_observed(inbox).await.expect("hosted");
    let control = member.control().clone();
    let id = append_source_loaded(
        harness,
        &control,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()),
    )
    .await;
    harness
        .run(&control, move |q| {
            q.select(id, Transition::None).expect("select");
            q.play();
        })
        .await;
    steady(
        &render_take(harness, WARM, callback, Some(&control)).await,
        IN,
    );
    assert_eq!(snapshot.lock().at, frame(harness.host().position()));
    (member, snapshot, commands, receipts, control)
}

async fn eq_command(
    harness: &OfflinePlayer,
    control: &QueueControl<TestPools>,
    commands: &UnboundedSender<EqRequest>,
    at: When<SessionFrame>,
    change: DeckEqChange,
) -> Result<(), PlayError> {
    let (reply, result) = oneshot::channel();
    commands.send((at, change, Some(reply))).expect("inbox");
    harness
        .run(control, QueueControl::tick)
        .await
        .expect("drain");
    result.await.expect("reply")
}

async fn eq_takeover(callback: usize) -> Vec<f32> {
    let h = OfflinePlayer::with_sample_rate(options(callback, None), SAMPLE_RATE).await;
    let (member, snapshot, commands, mut receipts, control) = hosted(&h, 1, callback).await;
    let start = h.host().position();
    let first = start + FIRST;
    let takeover = first + TAKE;
    let layout = snapshot.lock().eq.layout().expect("layout");
    let band = DeckParameter::EqBand { band: 0, layout };
    let p = sweep(band, first, 128, 0.0, -12.0, shape());
    h.run(&control, move |q| q.deck_programs(vec![p]))
        .await
        .expect("EQ");
    let prefix = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&h, prefix, callback, Some(&control)).await;
    let before = snapshot.lock().clone();
    assert!(before.eq.program(0).is_some());
    let gain = GainDb::checked(-3.0).expect("target");
    let write = |at| {
        eq_command(
            &h,
            &control,
            &commands,
            When::At(at),
            DeckEqChange::Gain {
                band: 0,
                layout,
                gain,
            },
        )
    };
    let late = SessionFrame::new(i64::from(before.at) - 1);
    assert!(matches!(write(late).await, Err(PlayError::Late)));
    assert_eq!(*snapshot.lock(), before);
    write(frame(takeover)).await.expect("takeover");
    take.extend(render_take(&h, 128 + GLIDE - 8, callback, Some(&control)).await);
    let smoothing = EqConfig::builder(kithara_test_utils::bufpool::pools())
        .build()
        .smoothing();
    let coeff = SmoothingFilterCoeff::new(rate(), smoothing.smooth_seconds, smoothing.settle_ratio);
    let lin = |db: GainDb| 10.0_f32.powf(f32::from(db) / 20.0);
    let value = |at| lin(GainDb::from(narrow(cubic(at, first, 128, 0.0, -12.0))));
    let step = |filter: &mut SmoothingFilter| {
        filter.process(lin(gain), coeff);
        filter.try_settle(lin(gain), DEFAULT_GAIN_SPAN, smoothing.settle_ratio);
        IN * filter.z1
    };
    let sample = take[usize::try_from(takeover - start).expect("frame") * CH];
    for wrong in [1.0, value(takeover - 1)] {
        assert_ne!(
            sample.to_bits(),
            step(&mut SmoothingFilter::new(wrong)).to_bits()
        );
    }
    let mut filter = SmoothingFilter::new(value(takeover));
    check_pcm(&take, start, true, |at| {
        if at < takeover {
            IN * value(at)
        } else {
            step(&mut filter)
        }
    });
    assert_eq!(
        receipts.try_recv().ok(),
        Some((band, ProgramVerdict::Superseded))
    );
    assert!(receipts.try_recv().is_err());
    assert_eq!(snapshot.lock().eq.program(0), None);
    assert!(snapshot.lock().eq.authority(0).is_some());
    assert_eq!(snapshot.lock().metrics.underruns(), 0);
    assert_eq!(h.metrics().underruns(), 0);
    drop(member);
    h.close().await;
    take
}

async fn slot_take(callback: usize) -> Vec<f32> {
    let h = prepared(callback).await;
    let item = h.with_queue(|q| q.current().expect("item").id).await;
    let start = h.host().position();
    let first = start + FIRST;
    let takeover = first + 101;
    let points = vec![
        point(first, 1.0, shape()),
        point(first + 256, 0.25, CurveShape::HOLD),
    ];
    let p = SlotGainProgram::new(points).expect("gain");
    h.with_queue(move |q| q.gain_program(item, p))
        .await
        .expect("slot program");
    let (take, before) = capture(&h, callback, 256, takeover, 12, move |q, at| {
        q.gain_program(
            item,
            SlotGainProgram::manual(at, 0.75).expect("manual gain"),
        )
    })
    .await;
    let output = |s: &DeckSnapshot| {
        s.slots
            .iter()
            .find(|s| s.binding.is_some_and(|b| b.item() == item))
            .expect("slot")
            .output
    };
    assert!(output(&before).program().is_some());
    let gain = |at| cubic(at, first, 256, 1.0, 0.25);
    let step = |glide: &mut SmoothedParam64| {
        glide.next_smoothed();
        glide.settle();
        IN * narrow(glide.current_value())
    };
    let sample = take[usize::try_from(takeover - start).expect("frame") * CH];
    let slot_glide = |origin| control_glide(origin, 0.75, rate());
    for wrong in [1.0, gain(takeover - 1)] {
        assert_ne!(sample.to_bits(), step(&mut slot_glide(wrong)).to_bits());
    }
    let mut glide = slot_glide(gain(takeover));
    check_pcm(&take, start, true, |at| {
        if at < takeover {
            IN * narrow(gain(at))
        } else {
            step(&mut glide)
        }
    });
    let field = output(&h.deck_snapshot());
    assert_eq!((field.program(), field.authority().is_some()), (None, true));
    h.close().await;
    take
}

fn fx_mix(dry: f32, wet: f32, mix: f32) -> f32 {
    wet.mul_add(mix, dry * (1.0 - mix))
}

fn effect_step(glide: &mut SmoothedParam64, from: f64, to: f64) -> f64 {
    if !glide.has_settled() {
        glide.next_smoothed();
        glide.settle();
    }
    let mut sample = [glide.current_value()];
    CurveShape::LINEAR.process(&mut sample, [from, to]);
    sample[0]
}

const ROUTE: DeckParameter = DeckParameter::Fx {
    unit: 0,
    target: FxTarget::Route,
};
const PARAM: DeckParameter = DeckParameter::Fx {
    unit: 0,
    target: FxTarget::Param(0),
};

async fn fx_player(callback: usize, value: RouteKnob) -> OfflinePlayer {
    let rack = vec![SlotScale::slot(1.0)];
    let opts = options(callback, Some(Vec::new()));
    let h = load(OfflinePlayer::with_fx_rack(rack, opts, SAMPLE_RATE).await).await;
    let route = DeckFxChange::Route { unit: 0, value };
    h.with_queue(move |q| q.fx(When::Next, vec![route]))
        .await
        .expect("route");
    h
}

async fn fx_param_take(callback: usize) -> Vec<f32> {
    let h = fx_player(callback, RouteKnob::MAX).await;
    steady(&render_take(&h, WARM, callback, None).await, IN);
    let start = h.host().position();
    let first = start + FIRST;
    let takeover = first + 96;
    let route = sweep(ROUTE, first, 512, 1.0, 0.5, CurveShape::LINEAR);
    let param = sweep(PARAM, first, 256, 1.0, 0.25, shape());
    schedule(&h, vec![route, param]).await;
    let change = DeckFxChange::Param {
        unit: 0,
        change: FxParamChange {
            index: 0,
            value: 1.5,
        },
    };
    let (take, before) = capture(&h, callback, 512, takeover, -1, move |q, at| {
        q.fx(When::At(at), vec![change]).map(drop)
    })
    .await;
    let prior = before.parameter(ROUTE).expect("route");
    assert!(prior.program().is_some() && prior.authority().is_some());
    assert!(before.parameter(PARAM).expect("gain").program().is_some());
    let origin = cubic(takeover, first, 256, 1.0, 0.25);
    assert_eq!(origin.to_bits(), 0.7626953125_f64.to_bits());
    let mix = |at| narrow(at_curve(at, first, 512, 1.0, 0.5, CurveShape::LINEAR));
    let wet = |at, gain| fx_mix(IN, narrow(f64::from(IN) * gain), mix(at));
    let new_effect = || control_glide(0.0, 1.0, rate());
    let sample = take[usize::try_from(takeover - start).expect("frame") * CH];
    for wrong in [1.0, cubic(takeover - 1, first, 256, 1.0, 0.25)] {
        let gain = effect_step(&mut new_effect(), wrong, 1.5);
        assert_ne!(sample.to_bits(), wet(takeover, gain).to_bits());
    }
    let mut glide = new_effect();
    check_pcm(&take, start, false, |at| {
        let gain = if at < takeover {
            cubic(at, first, 256, 1.0, 0.25)
        } else {
            effect_step(&mut glide, origin, 1.5)
        };
        wet(at, gain)
    });
    let snap = h.deck_snapshot();
    let gain = snap.parameter(PARAM).expect("parameter");
    assert_eq!((gain.program(), gain.value()), (None, Some(1.5)));
    assert!(gain.authority().is_some());
    let current = snap.parameter(ROUTE).expect("route");
    assert_eq!(
        (current.program(), current.authority()),
        (prior.program(), prior.authority())
    );
    assert_eq!(current.value(), Some(0.5));
    h.close().await;
    take
}

async fn fx_route_take(callback: usize) -> Vec<f32> {
    let h = fx_player(callback, RouteKnob::checked(0.25).expect("route")).await;
    h.host()
        .with(|host| host.set_limiter_enabled(false))
        .await
        .expect("bypass the limiter for the full-scale route ramp");
    let gain = FxSlotChange::new(Rack(0), 0, 2.0);
    h.host().fx(When::Next, vec![gain]).await.expect("gain");
    let _ = render_take(&h, WARM, callback, None).await;
    let start = h.host().position();
    let first = start + FIRST;
    let takeover = first + 64;
    let route = sweep(ROUTE, first, 128, 0.25, 0.75, CurveShape::LINEAR);
    schedule(&h, vec![route]).await;
    let change = DeckFxChange::Route {
        unit: 0,
        value: RouteKnob::MAX,
    };
    let (take, before) = capture(&h, callback, 128, takeover, -1, move |q, at| {
        q.fx(When::At(at), vec![change]).map(drop)
    })
    .await;
    assert!(before.parameter(ROUTE).expect("route").program().is_some());
    let level = |at| at_curve(at, first, 128, 0.25, 0.75, CurveShape::LINEAR);
    assert_eq!(level(takeover).to_bits(), 0.5_f64.to_bits());
    let steps = (u64::from(SAMPLE_RATE) * 5).div_ceil(1000);
    check_pcm(&take, start, false, |at| {
        let mix = if at < takeover {
            narrow(level(at))
        } else {
            let step = (at - takeover + 1).min(steps);
            0.5 + 0.5 * (step.to_f32().expect("step") / steps.to_f32().expect("duration"))
        };
        fx_mix(IN, IN * 2.0, mix)
    });
    let field = h.deck_snapshot().parameter(ROUTE).expect("route");
    assert_eq!((field.program(), field.authority().is_some()), (None, true));
    h.close().await;
    take
}

#[kithara::test(tokio, platform = all)]
#[case::trim(InputTrim)]
#[case::volume(Volume)]
#[case::crossfader(Crossfader)]
async fn public_channel_cubic_takeover_starts_from_evaluated_value_across_partitions(
    #[case] channel: DeckParameter,
) {
    assert_eq!(
        bits(&channel_take(channel, 64).await),
        bits(&channel_take(channel, 13).await)
    );
}

#[kithara::test(tokio, platform = all)]
async fn public_eq_cubic_takeover_starts_from_evaluated_value_and_preserves_late_refusal() {
    assert_eq!(bits(&eq_takeover(64).await), bits(&eq_takeover(13).await));
}

#[kithara::test(tokio, platform = all)]
async fn public_one_eq_band_takeover_preserves_other_bands_filter_fader_and_slot_gain() {
    let layout = generate_log_spaced_bands(2);
    let options = options(64, Some(layout));
    let h = load(OfflinePlayer::with_sample_rate(options, SAMPLE_RATE).await).await;
    let _ = render_take(&h, WARM, 64, None).await;
    let item = h.with_queue(|q| q.current().expect("item").id).await;
    let first = h.host().position() + 256;
    let layout = h.deck_snapshot().eq.layout().expect("layout");
    let band = |band| DeckParameter::EqBand { band, layout };
    let ramp = |field, a, b| sweep(field, first, 512, a, b, CurveShape::LINEAR);
    let programs = vec![
        ramp(band(0), 0.0, -6.0),
        ramp(band(1), 0.0, -12.0),
        ramp(DeckParameter::Filter, 0.0, -0.5),
        ramp(Volume, 1.0, 0.5),
    ];
    schedule(&h, programs).await;
    let points = vec![
        point(first, 1.0, CurveShape::LINEAR),
        point(first + 512, 0.5, CurveShape::HOLD),
    ];
    let gain = SlotGainProgram::new(points).expect("gain");
    h.with_queue(move |q| q.gain_program(item, gain))
        .await
        .expect("slot program");
    let _ = render_take(&h, 320, 64, None).await;
    h.with_queue(|q| q.set_eq_gain(0, -3.0))
        .await
        .expect("band takeover");
    let _ = render_take(&h, 512 + GLIDE, 64, None).await;
    let snap = h.deck_snapshot();
    assert_eq!(snap.eq.program(0), None);
    assert!(snap.eq.authority(0).is_some());
    assert_eq!(snap.eq.gain(0), GainDb::checked(-3.0));
    assert!(snap.eq.program(1).is_some() && snap.eq.authority(1).is_none());
    assert_eq!(snap.eq.gain(1), GainDb::checked(-12.0));
    assert!(snap.filter.program().is_some() && snap.filter.authority().is_none());
    assert_eq!(snap.filter.knob().to_bits(), (-0.5_f64).to_bits());
    let volume = snap.parameter(Volume).expect("vol");
    assert!(volume.program().is_some() && volume.authority().is_none());
    assert_eq!(volume.value().map(f64::to_bits), Some(0.5_f64.to_bits()));
    let output = snap
        .slots
        .into_iter()
        .find(|s| s.binding.is_some_and(|b| b.item() == item))
        .expect("slot")
        .output;
    assert!(output.program().is_some() && output.authority().is_none());
    assert_eq!(output.gain().to_bits(), 0.5_f64.to_bits());
    assert_eq!(h.metrics().underruns(), 0);
    h.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn public_fx_param_and_route_takeover_keep_unrelated_target_running() {
    assert_eq!(
        bits(&fx_param_take(64).await),
        bits(&fx_param_take(13).await)
    );
    assert_eq!(
        bits(&fx_route_take(64).await),
        bits(&fx_route_take(13).await)
    );
}

#[kithara::test(tokio, platform = all)]
async fn public_slot_gain_cubic_takeover_and_late_refusal_across_partitions() {
    assert_eq!(bits(&slot_take(64).await), bits(&slot_take(13).await));
}

#[kithara::test(tokio, platform = all)]
async fn public_same_frame_knot_and_manual_write_keeps_manual_owner_and_delayed_receipt_contract() {
    let h = OfflinePlayer::with_sample_rate(options(64, Some(Vec::new())), SAMPLE_RATE).await;

    let (member, snapshot, _, mut receipts, control) = hosted(&h, 0, 64).await;
    let start = h.host().position();
    let first = start + FIRST;
    let mid = first + 64;
    let linear = CurveShape::LINEAR;
    let knots = vec![
        point(first, 1.0, linear),
        point(mid, 0.5, linear),
        point(first + 192, 0.25, CurveShape::HOLD),
    ];
    let volume = program(Volume, knots);
    let cross = sweep(Crossfader, first, 384, 1.0, 0.5, linear);
    h.run(&control, move |q| q.deck_programs(vec![volume, cross]))
        .await
        .expect("batch");
    let write = DeckMixSettingsChange::Volume(FaderValue::checked(0.75).expect("volume"));
    h.run(&control, move |q| q.mix(When::At(frame(mid)), write))
        .await
        .expect("knot write");
    let early_n = usize::try_from(FIRST + 200).expect("early");
    let early = render_take(&h, early_n, 64, Some(&control)).await;
    let mut glide = SmoothedParam::new(0.25, 1.0, SmootherConfig::default(), rate());
    glide.set_value(0.5625);
    let cross = |at| narrow(at_curve(at, first, 384, 1.0, 0.5, linear));
    check_pcm(&early, start, true, |at| {
        let volume = if at < mid {
            let n = narrow(at_curve(at, first, 64, 1.0, 0.5, linear));
            n * n
        } else {
            step_f32(&mut glide)
        };
        IN * (volume * cross(at))
    });
    let dropped = IN * (0.0625 * cross(first + 192));
    let sample = early[usize::try_from(FIRST + 192).expect("hold") * CH];
    assert_ne!(sample.to_bits(), dropped.to_bits());
    let field = |parameter| snapshot.lock().parameter(parameter).expect("channel");
    let vol = field(Volume);
    assert_eq!(vol.program(), None);
    let manual_auth = vol.authority().expect("manual owner");
    assert!(receipts.try_recv().is_err());
    let _ = render_take(&h, 312, 64, Some(&control)).await;
    let replies = [(); 2].map(|()| receipts.try_recv().expect("verdict"));
    assert!(receipts.try_recv().is_err());
    assert!(replies.contains(&(Volume, ProgramVerdict::Superseded)));
    assert!(replies.contains(&(Crossfader, ProgramVerdict::Completed)));
    let vol = field(Volume);
    assert_eq!((vol.authority(), vol.program()), (Some(manual_auth), None));
    let cross = field(Crossfader);
    assert!(cross.program().is_some());
    assert_eq!(cross.value(), Some(0.5));
    let late = render_take(&h, GLIDE, 64, Some(&control)).await;
    steady(&late, IN * (0.5625 * 0.5));
    assert_eq!(snapshot.lock().metrics.underruns(), 0);
    assert_eq!(h.metrics().underruns(), 0);
    drop(member);
    h.close().await;
}
