#![cfg(not(target_arch = "wasm32"))]
use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    command::When,
    dsp::param::{
        DEFAULT_GAIN_SPAN, SmoothedParam, SmoothedParam64, SmootherConfig, SmoothingFilter,
        SmoothingFilterCoeff,
    },
    effects::{
        DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxSlotParam,
        eq::{EqConfig, generate_log_spaced_bands},
    },
    host::{DeckControl, HostOwned},
    platform::{
        sync::{Arc, Mutex},
        tokio::sync::{
            mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
            oneshot,
        },
    },
    play::{
        CrossfaderGain, CurveShape, DeckEqChange, DeckFxChange, DeckMixSettingsChange,
        DeckMixerConfig, DeckParameter, DeckPart, DeckPass, DeckProgram, DeckSnapshot,
        EqBandConfig, FxSlotAddress::Rack, FxSlotChange, FxTarget, GainDb, HostedDeck,
        LayoutRevision, Outbox, ParameterKnot, PlayError, PlayWorker, ProgramVerdict, Returned,
        RouteKnob, SlotGainProgram, TrackReceipt, Trim,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueError, Transition},
    signal::{FaderValue, SessionFrame},
    warp::WarpConfig,
};
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    memory_asset_store,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, append_source_loaded, asset_source,
        fx_slot_with_params, host::ObservedDeck,
    },
};
use kithara_test_fixtures::assets;
use num_traits::ToPrimitive;

use super::cases::{SAMPLE_RATE, load_source};

const CH: usize = 2;
const IN: f32 = 0.5;
const WARM: usize = 4096;
const FIRST: u64 = 128;
const TAKE: u64 = 37;
const GLIDE: usize = 3072;

#[derive(Clone, Copy, Debug)]
enum Channel {
    Trim,
    Volume,
    Crossfader,
}

struct TakeoverInbox {
    queue: Queue<TestPools>,
    commands: UnboundedReceiver<(
        When<SessionFrame>,
        DeckEqChange,
        oneshot::Sender<Result<(), PlayError>>,
    )>,
    returned: UnboundedSender<(DeckParameter, ProgramVerdict)>,
}

struct GainEffect {
    parameters: [FxParamDescriptor; 1],
    gain: f64,
}

impl GainEffect {
    fn new() -> Self {
        Self {
            parameters: [FxParamDescriptor::checked(
                0.0..=2.0,
                FxParamUnit::Ratio,
                Some(FxParamMapping::Linear),
            )
            .expect("gain domain")],
            gain: 1.0,
        }
    }
}

impl DeckEffect for GainEffect {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = (f64::from(*sample) * self.gain).to_f32().expect("wet");
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, change: FxParamChange) {
        if change.index == 0 {
            self.gain = change.value;
        }
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

impl TakeoverInbox {
    fn apply_eq(&mut self, out: &mut Outbox<'_>) {
        while let Ok((at, change, reply)) = self.commands.try_recv() {
            let _ = reply.send(out.eq_at(at, vec![change]).map(|_| ()));
        }
    }
}

impl DeckControl for TakeoverInbox {
    type Control = QueueControl<TestPools>;

    fn control(&self) -> Self::Control {
        self.queue.control()
    }
}

impl HostedDeck<TestPools> for TakeoverInbox {
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.apply_eq(out);
        self.queue.drain(pass, out);
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        if let TrackReceipt::Deck { batch, .. } = &receipt {
            for part in &batch.commands {
                if let DeckPart::Returned(Returned::Program(program)) = part {
                    let _ = self.returned.send((program.parameter(), program.verdict()));
                }
            }
        }
        self.queue.settle(receipt, pass, out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.apply_eq(out);
        self.queue.tick(pass, out);
    }

    delegate::delegate! {
        to self.queue {
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<TestPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: std::task::Waker);
            fn release(&mut self);
        }
    }
}

fn frame(at: u64) -> SessionFrame {
    SessionFrame::new(i64::try_from(at).expect("frame"))
}

fn bits(pcm: &[f32]) -> Vec<u32> {
    pcm.iter().copied().map(f32::to_bits).collect()
}

fn rate() -> NonZeroU32 {
    NonZeroU32::new(SAMPLE_RATE).expect("rate")
}

fn knot(at: u64, value: f64, shape: CurveShape) -> ParameterKnot {
    ParameterKnot::new(frame(at), value, shape).expect("knot")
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

fn lin(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

fn mix_of(channel: Channel, value: f32) -> DeckMixSettingsChange {
    match channel {
        Channel::Trim => DeckMixSettingsChange::Trim(Trim::checked(value).expect("trim")),
        Channel::Volume => DeckMixSettingsChange::Volume(FaderValue::checked(value).expect("vol")),
        Channel::Crossfader => {
            DeckMixSettingsChange::Crossfader(CrossfaderGain::checked(value).expect("xf"))
        }
    }
}

fn param_of(channel: Channel) -> DeckParameter {
    match channel {
        Channel::Trim => DeckParameter::Trim,
        Channel::Volume => DeckParameter::Volume,
        Channel::Crossfader => DeckParameter::Crossfader,
    }
}

fn gain_of(channel: Channel, native: f32) -> f32 {
    if matches!(channel, Channel::Volume) {
        native * native
    } else {
        native
    }
}

fn options(callback: usize, layout: Option<Vec<EqBandConfig>>) -> OfflinePlayerOptions {
    let mut builder = OfflinePlayerOptions::builder()
        .block_on_underrun(true)
        .output_block_frames(NonZeroU32::new(u32::try_from(callback).expect("cb")).expect("nz"))
        .warp(
            WarpConfig::builder()
                .render_quantum_frames(NonZeroUsize::new(callback).expect("q"))
                .build(),
        );
    if let Some(layout) = layout {
        builder = builder.eq_layout(layout);
    }
    builder.build()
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

async fn prepared(callback: usize, layout: Option<Vec<EqBandConfig>>) -> OfflinePlayer {
    let harness = load_source(
        OfflinePlayer::with_sample_rate(options(callback, layout), SAMPLE_RATE).await,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let warm = render_take(&harness, WARM, callback, None).await;
    assert!(
        warm[warm.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == IN.to_bits())
    );
    assert_eq!(
        i64::from(harness.deck_snapshot().at),
        i64::try_from(harness.host().position()).expect("clock")
    );
    harness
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

fn channel_native(at: u64, first: u64) -> f32 {
    if at < first {
        1.0
    } else if at < first + 128 {
        narrow(cubic(at, first, 128, 0.75, 0.5))
    } else if at < first + 256 {
        narrow(cubic(at, first + 128, 128, 0.5, 0.25))
    } else {
        0.25
    }
}

fn channel_glide(channel: Channel, origin: f32) -> SmoothedParam {
    let mut glide = SmoothedParam::new(
        gain_of(channel, origin),
        1.0,
        SmootherConfig::default(),
        rate(),
    );
    glide.set_value(gain_of(channel, 0.875));
    glide
}

fn channel_oracle(channel: Channel, start: u64, first: u64, takeover: u64, n: usize) -> Vec<f32> {
    let mut glide = channel_glide(channel, channel_native(takeover, first));
    (0..n)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let gain = if at < takeover {
                gain_of(channel, channel_native(at, first))
            } else {
                step_f32(&mut glide)
            };
            [IN * gain; CH]
        })
        .collect()
}

fn wrong_channel(channel: Channel, origin: f32) -> f32 {
    IN * step_f32(&mut channel_glide(channel, origin))
}

async fn channel_take(channel: Channel, callback: usize) -> Vec<f32> {
    let harness = prepared(callback, Some(Vec::new())).await;
    let start = harness.host().position();
    let first = start + FIRST;
    let takeover = first + TAKE;
    let origin = cubic(takeover, first, 128, 0.75, 0.5);
    assert_ne!(origin.to_bits(), 0.75_f64.to_bits());
    assert_ne!(
        origin.to_bits(),
        cubic(takeover - 1, first, 128, 0.75, 0.5).to_bits()
    );
    harness
        .with_queue({
            let p = program(
                param_of(channel),
                vec![
                    knot(first, 0.75, shape()),
                    knot(first + 128, 0.5, shape()),
                    knot(first + 256, 0.25, CurveShape::HOLD),
                ],
            );
            move |q| q.deck_programs(vec![p])
        })
        .await
        .expect("program");
    let into = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&harness, into, callback, None).await;
    assert!(
        harness
            .deck_snapshot()
            .parameter(param_of(channel))
            .expect("ch")
            .program()
            .is_some()
    );
    let frontier = harness.deck_snapshot().at;
    assert!(matches!(
        harness
            .with_queue(move |q| q.mix(
                When::At(SessionFrame::new(i64::from(frontier).saturating_sub(1))),
                mix_of(channel, 0.875)
            ))
            .await,
        Err(QueueError::Play(PlayError::Late))
    ));
    assert!(
        harness
            .deck_snapshot()
            .parameter(param_of(channel))
            .expect("ch")
            .program()
            .is_some()
    );
    harness
        .with_queue(move |q| q.mix(When::At(frame(takeover)), mix_of(channel, 0.875)))
        .await
        .expect("takeover");
    let rest = usize::try_from(FIRST).expect("first") + 256 + GLIDE - into;
    take.extend(render_take(&harness, rest, callback, None).await);
    let sample = take[usize::try_from(takeover - start).expect("to") * CH];
    assert_ne!(sample.to_bits(), wrong_channel(channel, 0.75).to_bits());
    assert_ne!(
        sample.to_bits(),
        wrong_channel(channel, channel_native(takeover - 1, first)).to_bits()
    );
    assert_eq!(
        bits(&take),
        bits(&channel_oracle(
            channel,
            start,
            first,
            takeover,
            take.len() / CH
        ))
    );
    let field = harness
        .deck_snapshot()
        .parameter(param_of(channel))
        .expect("ch");
    assert_eq!((field.program(), field.authority().is_some()), (None, true));
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

type EqTx = UnboundedSender<(
    When<SessionFrame>,
    DeckEqChange,
    oneshot::Sender<Result<(), PlayError>>,
)>;

async fn hosted(
    harness: &OfflinePlayer,
    bands: usize,
) -> (
    HostOwned<ObservedDeck<TakeoverInbox>>,
    Arc<Mutex<DeckSnapshot>>,
    EqTx,
    UnboundedReceiver<(DeckParameter, ProgramVerdict)>,
    QueueControl<TestPools>,
) {
    let (commands, inbox) = unbounded_channel();
    let (returned, receipts) = unbounded_channel();
    let queue = Queue::new(
        QueueConfig::builder()
            .store(memory_asset_store())
            .prep(harness.resource_prep().clone())
            .mixer(DeckMixerConfig::builder().eq_bands(bands).build())
            .build(),
    );
    let (member, snapshot) = harness
        .host()
        .insert_observed(TakeoverInbox {
            queue,
            commands: inbox,
            returned,
        })
        .await
        .expect("hosted");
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
    (member, snapshot, commands, receipts, control)
}

async fn eq_command(
    harness: &OfflinePlayer,
    control: &QueueControl<TestPools>,
    commands: &EqTx,
    at: When<SessionFrame>,
    change: DeckEqChange,
) -> Result<(), PlayError> {
    let (reply, result) = oneshot::channel();
    commands.send((at, change, reply)).expect("inbox");
    harness
        .run(control, QueueControl::tick)
        .await
        .expect("drain");
    result.await.expect("reply")
}

fn eq_db(at: u64, first: u64) -> f64 {
    if at < first {
        0.0
    } else {
        cubic(at, first, 128, 0.0, -12.0)
    }
}

fn eq_gain(db: f64) -> GainDb {
    GainDb::from(narrow(db))
}

fn cut_band(layout: LayoutRevision) -> DeckEqChange {
    DeckEqChange::Gain {
        band: 0,
        layout,
        gain: GainDb::checked(-3.0).expect("dB"),
    }
}

fn eq_lin(db: f64) -> f32 {
    lin(f32::from(eq_gain(db)))
}

fn eq_smooth() -> (SmootherConfig, SmoothingFilterCoeff) {
    let smoothing = EqConfig::builder(kithara_test_utils::bufpool::pools())
        .build()
        .smoothing();
    (
        smoothing,
        SmoothingFilterCoeff::new(rate(), smoothing.smooth_seconds, smoothing.settle_ratio),
    )
}

fn eq_oracle(start: u64, first: u64, takeover: u64, n: usize) -> Vec<f32> {
    let (smoothing, coeff) = eq_smooth();
    let target = lin(f32::from(GainDb::checked(-3.0).expect("dB")));
    let mut filter = SmoothingFilter::new(eq_lin(eq_db(takeover, first)));
    (0..n)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let gain = if at < takeover {
                eq_lin(eq_db(at, first))
            } else {
                filter.process(target, coeff);
                filter.try_settle(target, DEFAULT_GAIN_SPAN, smoothing.settle_ratio);
                filter.z1
            };
            [IN * gain; CH]
        })
        .collect()
}

fn wrong_eq(origin_db: f64) -> f32 {
    let (smoothing, coeff) = eq_smooth();
    let target = lin(-3.0);
    let mut filter = SmoothingFilter::new(eq_lin(origin_db));
    filter.process(target, coeff);
    filter.try_settle(target, DEFAULT_GAIN_SPAN, smoothing.settle_ratio);
    IN * filter.z1
}

async fn eq_takeover(callback: usize) -> Vec<f32> {
    let harness = OfflinePlayer::with_sample_rate(options(callback, None), SAMPLE_RATE).await;
    let (member, snapshot, commands, mut receipts, control) = hosted(&harness, 1).await;
    let warm = render_take(&harness, WARM, callback, Some(&control)).await;
    assert!(
        warm[warm.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == IN.to_bits())
    );
    let start = harness.host().position();
    assert_eq!(
        i64::from(snapshot.lock().at),
        i64::try_from(start).expect("at")
    );
    let first = start + FIRST;
    let takeover = first + TAKE;
    let layout = snapshot.lock().eq.layout().expect("layout");
    let band = DeckParameter::EqBand { band: 0, layout };
    harness
        .run(&control, {
            let p = program(
                band,
                vec![
                    knot(first, 0.0, shape()),
                    knot(first + 128, -12.0, CurveShape::HOLD),
                ],
            );
            move |q| q.deck_programs(vec![p])
        })
        .await
        .expect("eq program");
    let into = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&harness, into, callback, Some(&control)).await;
    assert!(snapshot.lock().eq.program(0).is_some());
    let frontier = snapshot.lock().at;
    assert!(matches!(
        eq_command(
            &harness,
            &control,
            &commands,
            When::At(SessionFrame::new(i64::from(frontier).saturating_sub(1))),
            cut_band(layout),
        )
        .await,
        Err(PlayError::Late)
    ));
    assert!(snapshot.lock().eq.program(0).is_some());
    eq_command(
        &harness,
        &control,
        &commands,
        When::At(frame(takeover)),
        cut_band(layout),
    )
    .await
    .expect("eq takeover");
    let rest = usize::try_from(FIRST).expect("first") + 128 + GLIDE - into;
    take.extend(render_take(&harness, rest, callback, Some(&control)).await);
    let sample = take[usize::try_from(takeover - start).expect("to") * CH];
    assert_ne!(sample.to_bits(), wrong_eq(0.0).to_bits());
    assert_ne!(
        sample.to_bits(),
        wrong_eq(eq_db(takeover - 1, first)).to_bits()
    );
    assert_eq!(
        bits(&take),
        bits(&eq_oracle(start, first, takeover, take.len() / CH))
    );
    let mut saw = false;
    while let Ok((parameter, verdict)) = receipts.try_recv() {
        if parameter == band {
            assert_eq!(verdict, ProgramVerdict::Superseded);
            saw = true;
        }
    }
    assert!(saw);
    assert_eq!(snapshot.lock().eq.program(0), None);
    assert!(snapshot.lock().eq.authority(0).is_some());
    assert_eq!(snapshot.lock().metrics.underruns(), 0);
    assert_eq!(harness.metrics().underruns(), 0);
    drop(member);
    harness.close().await;
    take
}

fn slot_gain(at: u64, first: u64) -> f64 {
    if at < first {
        1.0
    } else {
        cubic(at, first, 256, 1.0, 0.25)
    }
}

fn slot_glide(origin: f64) -> SmoothedParam64 {
    let mut glide = SmoothedParam64::new(
        origin,
        (0.75 - origin).abs(),
        SmootherConfig::default(),
        rate(),
    );
    glide.set_value(0.75);
    glide
}

fn slot_oracle(start: u64, first: u64, takeover: u64, n: usize) -> Vec<f32> {
    let mut glide = slot_glide(slot_gain(takeover, first));
    (0..n)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let gain = if at < takeover {
                slot_gain(at, first)
            } else {
                glide.next_smoothed();
                glide.settle();
                glide.current_value()
            };
            [IN * narrow(gain); CH]
        })
        .collect()
}

fn wrong_slot(origin: f64) -> f32 {
    let mut glide = slot_glide(origin);
    glide.next_smoothed();
    glide.settle();
    IN * narrow(glide.current_value())
}

async fn slot_take(callback: usize) -> Vec<f32> {
    let harness = prepared(callback, Some(Vec::new())).await;
    let item = harness.with_queue(|q| q.current().expect("item").id).await;
    let start = harness.host().position();
    let first = start + FIRST;
    let takeover = first + 101;
    harness
        .with_queue({
            let p = SlotGainProgram::new(vec![
                knot(first, 1.0, shape()),
                knot(first + 256, 0.25, CurveShape::HOLD),
            ])
            .expect("slot");
            move |q| q.gain_program(item, p)
        })
        .await
        .expect("slot program");
    let into = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&harness, into, callback, None).await;
    assert!(
        harness
            .deck_snapshot()
            .slots
            .iter()
            .find(|s| s.binding.is_some_and(|b| b.item() == item))
            .expect("slot")
            .output
            .program()
            .is_some()
    );
    let frontier = harness.deck_snapshot().at;
    assert!(matches!(
        harness
            .with_queue({
                let late =
                    SlotGainProgram::manual(SessionFrame::new(i64::from(frontier) + 12), 0.75)
                        .expect("late");
                move |q| q.gain_program(item, late)
            })
            .await,
        Err(QueueError::Play(PlayError::Late))
    ));
    assert!(
        harness
            .deck_snapshot()
            .slots
            .iter()
            .find(|s| s.binding.is_some_and(|b| b.item() == item))
            .expect("slot")
            .output
            .program()
            .is_some()
    );
    harness
        .with_queue({
            let write = SlotGainProgram::manual(frame(takeover), 0.75).expect("manual");
            move |q| q.gain_program(item, write)
        })
        .await
        .expect("slot takeover");
    let rest = usize::try_from(FIRST).expect("first") + 256 + GLIDE - into;
    take.extend(render_take(&harness, rest, callback, None).await);
    let sample = take[usize::try_from(takeover - start).expect("to") * CH];
    assert_ne!(sample.to_bits(), wrong_slot(1.0).to_bits());
    assert_ne!(
        sample.to_bits(),
        wrong_slot(slot_gain(takeover - 1, first)).to_bits()
    );
    assert_eq!(
        bits(&take),
        bits(&slot_oracle(start, first, takeover, take.len() / CH))
    );
    let output = harness
        .deck_snapshot()
        .slots
        .into_iter()
        .find(|s| s.binding.is_some_and(|b| b.item() == item))
        .expect("slot")
        .output;
    assert_eq!(
        (output.program(), output.authority().is_some()),
        (None, true)
    );
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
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

fn new_effect() -> SmoothedParam64 {
    let mut glide = SmoothedParam64::new(0.0, 1.0, SmootherConfig::default(), rate());
    glide.set_value(1.0);
    glide
}

async fn fx_player(callback: usize) -> OfflinePlayer {
    let domain =
        FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, Some(FxParamMapping::Linear))
            .expect("domain");
    load_source(
        OfflinePlayer::with_fx_rack(
            vec![fx_slot_with_params(
                vec![FxSlotParam::checked(domain, 1.0).expect("init")],
                || Box::new(GainEffect::new()),
            )],
            options(callback, Some(Vec::new())),
            SAMPLE_RATE,
        )
        .await,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await
}

fn route_param(unit: usize, target: FxTarget) -> DeckParameter {
    DeckParameter::Fx { unit, target }
}

fn ramp_mix(origin: f32, at: u64, takeover: u64, steps: u64) -> f32 {
    let step = (at - takeover + 1).min(steps);
    let step = f32::from(u16::try_from(step).expect("step"));
    let steps = f32::from(u16::try_from(steps).expect("steps"));
    origin + (1.0 - origin) * (step / steps)
}

async fn fx_param_take(callback: usize) -> Vec<f32> {
    let harness = fx_player(callback).await;
    harness
        .with_queue(|q| {
            q.fx(
                When::Next,
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::MAX,
                }],
            )
        })
        .await
        .expect("open");
    let warm = render_take(&harness, WARM, callback, None).await;
    assert!(
        warm[warm.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == IN.to_bits())
    );
    let start = harness.host().position();
    let first = start + FIRST;
    let takeover = first + 96;
    harness
        .with_queue({
            let route = program(
                route_param(0, FxTarget::Route),
                vec![
                    knot(first, 1.0, CurveShape::LINEAR),
                    knot(first + 512, 0.5, CurveShape::HOLD),
                ],
            );
            let param = program(
                route_param(0, FxTarget::Param(0)),
                vec![
                    knot(first, 1.0, shape()),
                    knot(first + 256, 0.25, CurveShape::HOLD),
                ],
            );
            move |q| q.deck_programs(vec![route, param])
        })
        .await
        .expect("fx programs");
    let into = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&harness, into, callback, None).await;
    let snap = harness.deck_snapshot();
    assert!(
        snap.parameter(route_param(0, FxTarget::Param(0)))
            .expect("p")
            .program()
            .is_some()
    );
    assert!(
        snap.parameter(route_param(0, FxTarget::Route))
            .expect("r")
            .program()
            .is_some()
    );
    let frontier = snap.at;
    let change = DeckFxChange::Param {
        unit: 0,
        change: FxParamChange {
            index: 0,
            value: 1.5,
        },
    };
    assert!(matches!(
        harness
            .with_queue(move |q| q.fx(
                When::At(SessionFrame::new(i64::from(frontier).saturating_sub(1))),
                vec![change],
            ))
            .await,
        Err(QueueError::Play(PlayError::Late))
    ));
    let snap = harness.deck_snapshot();
    assert!(
        snap.parameter(route_param(0, FxTarget::Param(0)))
            .expect("p")
            .program()
            .is_some()
    );
    assert!(
        snap.parameter(route_param(0, FxTarget::Route))
            .expect("r")
            .program()
            .is_some()
    );
    harness
        .with_queue(move |q| q.fx(When::At(frame(takeover)), vec![change]))
        .await
        .expect("param takeover");
    let rest = usize::try_from(FIRST).expect("first") + 512 + GLIDE - into;
    take.extend(render_take(&harness, rest, callback, None).await);
    let origin = cubic(takeover, first, 256, 1.0, 0.25);
    assert_eq!(origin.to_bits(), 0.7626953125_f64.to_bits());
    let mut glide = new_effect();
    let expected: Vec<f32> = (0..take.len() / CH)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let gain = if at < first {
                1.0
            } else if at < takeover {
                cubic(at, first, 256, 1.0, 0.25)
            } else {
                effect_step(&mut glide, origin, 1.5)
            };
            let mix = if at < first {
                1.0
            } else {
                at_curve(at, first, 512, 1.0, 0.5, CurveShape::LINEAR)
            };
            [fx_mix(IN, narrow(f64::from(IN) * gain), narrow(mix)); CH]
        })
        .collect();
    let sample = take[usize::try_from(takeover - start).expect("to") * CH];
    let mix = narrow(at_curve(takeover, first, 512, 1.0, 0.5, CurveShape::LINEAR));
    let mut prior = new_effect();
    let mut prev = new_effect();
    assert_ne!(
        sample.to_bits(),
        fx_mix(
            IN,
            narrow(f64::from(IN) * effect_step(&mut prior, 1.0, 1.5)),
            mix
        )
        .to_bits()
    );
    assert_ne!(
        sample.to_bits(),
        fx_mix(
            IN,
            narrow(
                f64::from(IN)
                    * effect_step(&mut prev, cubic(takeover - 1, first, 256, 1.0, 0.25), 1.5)
            ),
            mix
        )
        .to_bits()
    );
    for (offset, (&actual, &want)) in take.iter().zip(&expected).enumerate() {
        assert!(
            (actual - want).abs() <= 1e-6,
            "fx param sample {offset}: {actual} vs {want}"
        );
    }
    let snap = harness.deck_snapshot();
    let wet = snap
        .parameter(route_param(0, FxTarget::Param(0)))
        .expect("p");
    assert_eq!((wet.program(), wet.authority().is_some()), (None, true));
    let route = snap.parameter(route_param(0, FxTarget::Route)).expect("r");
    assert!(route.program().is_some());
    assert_eq!(route.authority(), None);
    assert_eq!(route.value().map(f64::to_bits), Some(0.5_f64.to_bits()));
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

async fn fx_route_take(callback: usize) -> Vec<f32> {
    let harness = fx_player(callback).await;
    harness
        .with_queue(|q| {
            q.fx(
                When::Next,
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::checked(0.25).expect("route"),
                }],
            )
        })
        .await
        .expect("route");
    harness
        .host()
        .fx(When::Next, vec![FxSlotChange::new(Rack(0), 0, 2.0)])
        .await
        .expect("gain");
    let _ = render_take(&harness, WARM, callback, None).await;
    let start = harness.host().position();
    let first = start + FIRST;
    let takeover = first + 64;
    harness
        .with_queue({
            let p = program(
                route_param(0, FxTarget::Route),
                vec![
                    knot(first, 0.25, CurveShape::LINEAR),
                    knot(first + 128, 0.75, CurveShape::HOLD),
                ],
            );
            move |q| q.deck_programs(vec![p])
        })
        .await
        .expect("route program");
    let into = usize::try_from(FIRST + 8).expect("prefix");
    let mut take = render_take(&harness, into, callback, None).await;
    assert!(
        harness
            .deck_snapshot()
            .parameter(route_param(0, FxTarget::Route))
            .expect("r")
            .program()
            .is_some()
    );
    let frontier = harness.deck_snapshot().at;
    assert!(matches!(
        harness
            .with_queue(move |q| q.fx(
                When::At(SessionFrame::new(i64::from(frontier).saturating_sub(1))),
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::MAX
                }]
            ))
            .await,
        Err(QueueError::Play(PlayError::Late))
    ));
    assert!(
        harness
            .deck_snapshot()
            .parameter(route_param(0, FxTarget::Route))
            .expect("r")
            .program()
            .is_some()
    );
    harness
        .with_queue(move |q| {
            q.fx(
                When::At(frame(takeover)),
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::MAX,
                }],
            )
        })
        .await
        .expect("route takeover");
    let rest = usize::try_from(FIRST).expect("first") + 128 + GLIDE - into;
    take.extend(render_take(&harness, rest, callback, None).await);
    let steps = (u64::from(SAMPLE_RATE) * 5).div_ceil(1000);
    let origin = at_curve(takeover, first, 128, 0.25, 0.75, CurveShape::LINEAR);
    assert_eq!(origin.to_bits(), 0.5_f64.to_bits());
    let expected: Vec<f32> = (0..take.len() / CH)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let mix = if at < takeover {
                narrow(if at < first {
                    0.25
                } else {
                    at_curve(at, first, 128, 0.25, 0.75, CurveShape::LINEAR)
                })
            } else {
                ramp_mix(narrow(origin), at, takeover, steps)
            };
            [fx_mix(IN, IN * 2.0, mix); CH]
        })
        .collect();
    for (offset, (&actual, &want)) in take.iter().zip(&expected).enumerate() {
        assert!(
            (actual - want).abs() <= 1e-6,
            "fx route sample {offset}: {actual} vs {want}"
        );
    }
    let field = harness
        .deck_snapshot()
        .parameter(route_param(0, FxTarget::Route))
        .expect("r");
    assert_eq!((field.program(), field.authority().is_some()), (None, true));
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

#[kithara::test(tokio, platform = all)]
#[case::trim(Channel::Trim)]
#[case::volume(Channel::Volume)]
#[case::crossfader(Channel::Crossfader)]
async fn public_channel_cubic_takeover_starts_from_evaluated_value_across_partitions(
    #[case] channel: Channel,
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
    let harness = load_source(
        OfflinePlayer::with_sample_rate(
            options(64, Some(generate_log_spaced_bands(2))),
            SAMPLE_RATE,
        )
        .await,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let _ = render_take(&harness, WARM, 64, None).await;
    let item = harness.with_queue(|q| q.current().expect("item").id).await;
    let start = harness.host().position();
    let first = start + 256;
    let last = first + 512;
    let layout = harness.deck_snapshot().eq.layout().expect("layout");
    harness
        .with_queue({
            let programs = vec![
                program(
                    DeckParameter::EqBand { band: 0, layout },
                    vec![
                        knot(first, 0.0, CurveShape::LINEAR),
                        knot(last, -6.0, CurveShape::HOLD),
                    ],
                ),
                program(
                    DeckParameter::EqBand { band: 1, layout },
                    vec![
                        knot(first, 0.0, CurveShape::LINEAR),
                        knot(last, -12.0, CurveShape::HOLD),
                    ],
                ),
                program(
                    DeckParameter::Filter,
                    vec![
                        knot(first, 0.0, CurveShape::LINEAR),
                        knot(last, -0.5, CurveShape::HOLD),
                    ],
                ),
                program(
                    DeckParameter::Volume,
                    vec![
                        knot(first, 1.0, CurveShape::LINEAR),
                        knot(last, 0.5, CurveShape::HOLD),
                    ],
                ),
            ];
            move |q| q.deck_programs(programs)
        })
        .await
        .expect("deck programs");
    harness
        .with_queue({
            let gain = SlotGainProgram::new(vec![
                knot(first, 1.0, CurveShape::LINEAR),
                knot(last, 0.5, CurveShape::HOLD),
            ])
            .expect("slot");
            move |q| q.gain_program(item, gain)
        })
        .await
        .expect("slot program");
    let _ = render_take(&harness, 320, 64, None).await;
    harness
        .with_queue(|q| q.set_eq_gain(0, -3.0))
        .await
        .expect("band takeover");
    let _ = render_take(&harness, 512 + GLIDE, 64, None).await;
    let snap = harness.deck_snapshot();
    assert_eq!(snap.eq.program(0), None);
    assert!(snap.eq.authority(0).is_some());
    assert_eq!(snap.eq.gain(0), GainDb::checked(-3.0));
    assert!(snap.eq.program(1).is_some() && snap.eq.authority(1).is_none());
    assert_eq!(snap.eq.gain(1), GainDb::checked(-12.0));
    assert!(snap.filter.program().is_some() && snap.filter.authority().is_none());
    assert_eq!(snap.filter.knob().to_bits(), (-0.5_f64).to_bits());
    let volume = snap.parameter(DeckParameter::Volume).expect("vol");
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
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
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
    let harness = OfflinePlayer::with_sample_rate(options(64, Some(Vec::new())), SAMPLE_RATE).await;
    let (member, snapshot, _commands, mut receipts, control) = hosted(&harness, 0).await;
    let warm = render_take(&harness, WARM, 64, Some(&control)).await;
    assert!(
        warm[warm.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == IN.to_bits())
    );
    let start = harness.host().position();
    assert_eq!(
        i64::from(snapshot.lock().at),
        i64::try_from(start).expect("at")
    );
    let first = start + FIRST;
    let mid = first + 64;
    harness
        .run(&control, {
            let volume = program(
                DeckParameter::Volume,
                vec![
                    knot(first, 1.0, CurveShape::LINEAR),
                    knot(mid, 0.5, CurveShape::LINEAR),
                    knot(first + 192, 0.25, CurveShape::HOLD),
                ],
            );
            let cross = program(
                DeckParameter::Crossfader,
                vec![
                    knot(first, 1.0, CurveShape::LINEAR),
                    knot(first + 384, 0.5, CurveShape::HOLD),
                ],
            );
            move |q| q.deck_programs(vec![volume, cross])
        })
        .await
        .expect("batch");
    harness
        .run(&control, move |q| {
            q.mix(
                When::At(frame(mid)),
                DeckMixSettingsChange::Volume(FaderValue::checked(0.75).expect("vol")),
            )
        })
        .await
        .expect("knot write");
    let early_n = usize::try_from(FIRST + 200).expect("early");
    let early = render_take(&harness, early_n, 64, Some(&control)).await;
    let mut glide = SmoothedParam::new(0.25, 1.0, SmootherConfig::default(), rate());
    glide.set_value(0.5625);
    let expected: Vec<f32> = (0..early_n)
        .flat_map(|i| {
            let at = start + u64::try_from(i).expect("i");
            let volume = if at < first {
                1.0
            } else if at < mid {
                let n = narrow(at_curve(at, first, 64, 1.0, 0.5, CurveShape::LINEAR));
                n * n
            } else {
                step_f32(&mut glide)
            };
            let cross = if at < first {
                1.0
            } else {
                narrow(at_curve(at, first, 384, 1.0, 0.5, CurveShape::LINEAR))
            };
            [IN * (volume * cross); CH]
        })
        .collect();
    assert_eq!(bits(&early), bits(&expected));
    let dropped = IN
        * (0.0625
            * narrow(at_curve(
                first + 192,
                first,
                384,
                1.0,
                0.5,
                CurveShape::LINEAR,
            )));
    assert_ne!(
        early[usize::try_from(FIRST + 192).expect("hold") * CH].to_bits(),
        dropped.to_bits()
    );
    let vol = snapshot
        .lock()
        .parameter(DeckParameter::Volume)
        .expect("vol");
    assert_eq!(vol.program(), None);
    let manual_auth = vol.authority().expect("manual owner");
    assert!(receipts.try_recv().is_err());
    let _ = render_take(&harness, 312, 64, Some(&control)).await;
    let mut saw = [false; 2];
    while let Ok((parameter, verdict)) = receipts.try_recv() {
        match parameter {
            DeckParameter::Volume => {
                assert_eq!(verdict, ProgramVerdict::Superseded);
                saw[0] = true;
            }
            DeckParameter::Crossfader => {
                assert_eq!(verdict, ProgramVerdict::Completed);
                saw[1] = true;
            }
            _ => {}
        }
    }
    assert_eq!(saw, [true, true]);
    let vol = snapshot
        .lock()
        .parameter(DeckParameter::Volume)
        .expect("vol");
    assert_eq!((vol.authority(), vol.program()), (Some(manual_auth), None));
    let cross = snapshot
        .lock()
        .parameter(DeckParameter::Crossfader)
        .expect("xf");
    assert!(cross.program().is_some());
    assert_eq!(cross.value().map(f64::to_bits), Some(0.5_f64.to_bits()));
    let late = render_take(&harness, GLIDE, 64, Some(&control)).await;
    let steady = IN * (0.5625 * 0.5);
    assert!(
        late[late.len() - 128..]
            .iter()
            .all(|s| s.to_bits() == steady.to_bits())
    );
    assert_eq!(snapshot.lock().metrics.underruns(), 0);
    assert_eq!(harness.metrics().underruns(), 0);
    drop(member);
    harness.close().await;
}
