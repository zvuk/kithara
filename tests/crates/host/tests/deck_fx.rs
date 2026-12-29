#![cfg(not(target_arch = "wasm32"))]
use std::{
    f64::consts::{FRAC_1_SQRT_2, PI},
    num::{NonZeroU32, NonZeroUsize},
};

use kithara::{
    command::When,
    dsp::param::DEFAULT_SMOOTH_SECONDS,
    effects::{
        DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit,
        delay::{DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass},
    },
    platform::{
        sync::{Arc, Mutex},
        time::Duration,
    },
    play::{DeckFxChange, DeckMixSettings, RouteKnob, Trim},
    queue::{QueueControl, TrackSource},
    signal::SessionFrame,
    warp::WarpConfig,
};
use kithara_integration_tests::offline::{
    OfflinePlayer, OfflinePlayerOptions, asset_source, fx_slot, host::FxSlot,
};
use kithara_test_fixtures::{asset::Asset, assets};
use kithara_test_utils::bufpool::pools;
use num_traits::ToPrimitive;

use crate::mix_tap::load_source;

const SAMPLE_RATE: u32 = 44_100;
const CALLBACK: usize = 64;
const CHANNELS: usize = 2;
const ECHO: usize = 2048;
const LEAD: usize = 4096;
const TAKE: usize = 16_384;
const DRY_AT: usize = LEAD + 1000 + 37;
const WET_AT: usize = DRY_AT + 4096;
const DELAY: usize = 256;
const DELAY_CAPACITY: usize = 2 * DELAY;
pub(super) const FLOOR: f32 = 1e-6;

#[derive(Debug)]
pub(super) struct Curve(pub(super) fn(f32) -> f32);

impl DeckEffect for Curve {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = (self.0)(*sample);
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

struct Echo {
    line: Vec<[f32; 2]>,
    cursor: usize,
    quiet: usize,
    heard: Option<Arc<Mutex<Vec<f32>>>>,
}

impl Echo {
    fn new(delay: usize) -> Self {
        Self {
            line: vec![[0.0; 2]; delay],
            cursor: 0,
            quiet: delay,
            heard: None,
        }
    }

    fn probe(heard: &Arc<Mutex<Vec<f32>>>) -> FxSlot {
        let heard = heard.clone();
        fx_slot(move || {
            Box::new(Self {
                heard: Some(heard.clone()),
                ..Self::new(0)
            })
        })
    }
}

impl DeckEffect for Echo {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, [left, right]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        if let Some(heard) = &self.heard {
            heard.lock().extend_from_slice(left);
        }
        for frame in 0..left.len() {
            let input = [left[frame], right[frame]];
            let [late_left, late_right] = self
                .line
                .get_mut(self.cursor)
                .map_or(input, |slot| std::mem::replace(slot, input));
            wet_left[frame] = late_left;
            wet_right[frame] = late_right;
            self.cursor = (self.cursor + 1) % self.line.len().max(1);
            self.quiet = if input == [0.0; 2] { self.quiet + 1 } else { 0 };
        }
    }

    fn reset(&mut self) {
        self.line.fill([0.0; 2]);
        self.quiet = self.line.len();
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.quiet >= self.line.len()
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

#[derive(Default)]
struct Clock(f32);

impl DeckEffect for Clock {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, _: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        const TICK: f32 = 1.0 / 65_536.0;

        for (left, right) in wet_left.iter_mut().zip(wet_right) {
            self.0 += TICK;
            (*left, *right) = (self.0, self.0);
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

pub(super) fn delay_time(frames: usize) -> DelayTime {
    DelayTime::checked(f64::from(
        u32::try_from(frames).expect("a test delay fits u32"),
    ))
    .expect("a representable delay")
}

/// Frames the test delay waits after its last loud write before its tail
/// ends. Equals its capacity plus decay frames for the slowest high-pass pole.
/// That Butterworth pole pair has radius `sqrt(a2)`.
fn delay_window() -> usize {
    let omega = 2.0 * PI * f64::from(f32::from(FeedbackHighPass::MIN)) / f64::from(SAMPLE_RATE);
    let alpha = omega.sin() / (2.0 * FRAC_1_SQRT_2);
    let a2 = (1.0 - alpha) / (1.0 + alpha);
    let decay = (f64::from(FLOOR).ln() / a2.sqrt().ln()).ceil();
    DELAY_CAPACITY + decay.to_usize().expect("a whole count of frames")
}

pub(super) fn delay_config(frames: usize) -> FeedbackDelayConfig {
    FeedbackDelayConfig::builder()
        .capacity(NonZeroUsize::new(2 * frames).expect("nonzero capacity"))
        .time(delay_time(frames))
        .feedback(Feedback::checked(0.5).expect("half is a feedback"))
        .high_pass(FeedbackHighPass::MIN)
        .build()
        .expect("initial delay fits its capacity")
}

pub(super) fn feedback_delay(frames: usize) -> FeedbackDelay {
    FeedbackDelay::new(
        NonZeroU32::new(SAMPLE_RATE).expect("nonzero sample rate"),
        delay_config(frames),
        &pools(),
    )
    .expect("the delay fits the test pools")
}

pub(super) fn route_to(unit: usize, value: RouteKnob) -> Vec<DeckFxChange> {
    vec![DeckFxChange::Route { unit, value }]
}

pub(super) fn wet_units(units: usize) -> Vec<DeckFxChange> {
    (0..units)
        .flat_map(|unit| route_to(unit, RouteKnob::MAX))
        .collect()
}

fn transition() -> usize {
    usize::try_from(SAMPLE_RATE.div_ceil(200)).expect("a transition fits usize")
}

fn wet(effect: &mut dyn DeckEffect, take: &[f32]) -> Vec<f32> {
    let (left, right): (Vec<f32>, Vec<f32>) = take
        .chunks(CHANNELS)
        .map(|frame| (frame[0], frame[1]))
        .unzip();
    let mut wet = [vec![0.0; left.len()], vec![0.0; right.len()]];
    let [wet_left, wet_right] = &mut wet;
    effect.process([&left, &right], [wet_left, wet_right]);
    wet_left
        .iter()
        .zip(wet_right.iter())
        .flat_map(|(left, right)| [*left, *right])
        .collect()
}

async fn deck(fx: Vec<FxSlot>, mix: DeckMixSettings) -> OfflinePlayer {
    OfflinePlayer::with_fx_rack(
        fx,
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .crossfade_duration(0.05)
            .output_block_frames(NonZeroU32::new(64).expect("nonzero callback size"))
            .warp(
                WarpConfig::builder()
                    .render_quantum_frames(NonZeroUsize::new(64).expect("nonzero quantum"))
                    .build(),
            )
            .mix(mix)
            .build(),
        SAMPLE_RATE,
    )
    .await
}

async fn render(harness: &OfflinePlayer, frames: usize) -> Vec<f32> {
    let mut output = Vec::with_capacity(frames * CHANNELS);
    for start in (0..frames).step_by(CALLBACK) {
        output.extend(harness.render(CALLBACK.min(frames - start)).await);
    }
    output
}

async fn set_up(harness: &OfflinePlayer, changes: Vec<DeckFxChange>) {
    send(harness, When::Next, changes).await;
    render(harness, transition()).await;
}

async fn send(harness: &OfflinePlayer, at: When<SessionFrame>, changes: Vec<DeckFxChange>) {
    harness
        .with_queue(move |queue| queue.fx(at, changes))
        .await
        .expect("the deck takes the FX batch");
}

/// Frames a deck ramp takes to settle: the product smoothing time.
/// Faders add one callback because they settle at callback end.
fn ramp() -> usize {
    let smoothing =
        Duration::from_secs_f32(DEFAULT_SMOOTH_SECONDS).as_nanos() * u128::from(SAMPLE_RATE);
    usize::try_from(smoothing.div_ceil(1_000_000_000)).expect("a ramp fits usize") + CALLBACK
}

fn at(base: u64, offset: usize) -> When<SessionFrame> {
    let frame = base + u64::try_from(offset).expect("offset fits u64");
    When::At(SessionFrame::new(
        i64::try_from(frame).expect("a test frame fits the session clock"),
    ))
}

async fn take(
    harness: OfflinePlayer,
    asset: Asset,
    setup: Vec<DeckFxChange>,
    timed: Vec<(usize, Vec<DeckFxChange>)>,
    pause: Option<usize>,
    frames: usize,
) -> Vec<f32> {
    if !setup.is_empty() {
        set_up(&harness, setup).await;
    }
    let harness = load_source(harness, asset_source(&asset).into()).await;
    let base = harness.host().position();
    let mut output = render(&harness, LEAD).await;
    for (offset, changes) in timed {
        send(&harness, at(base, offset), changes).await;
    }
    if let Some(pause) = pause {
        output.extend(render(&harness, pause - LEAD).await);
        harness.with_queue(QueueControl::pause).await;
    }
    output.extend(render(&harness, frames - output.len() / CHANNELS).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    output
}

async fn plain_take(asset: Asset, fx: Vec<FxSlot>) -> Vec<f32> {
    let setup = wet_units(fx.len());
    take(
        deck(fx, DeckMixSettings::default()).await,
        asset,
        setup,
        Vec::new(),
        None,
        TAKE,
    )
    .await
}

fn assert_same(actual: &[f32], expected: &[f32], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: length");
    let first = actual
        .iter()
        .zip(expected)
        .position(|(actual, expected)| actual != expected);
    assert_eq!(
        first,
        None,
        "{what}: first differing sample {:?}",
        first.map(|index| (index, actual[index], expected[index]))
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_chain_neutral_is_slot_sum() {
    let take = plain_take(assets::fixed_constant_wav_cd_fifth_1323000(), Vec::new()).await;
    assert!(
        take[take.len() - LEAD..]
            .iter()
            .all(|sample| sample.to_bits() == 0.2_f32.to_bits()),
        "a neutral deck sounds its one slot exactly"
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_chain_trim_scales_fx_input() {
    let unity = Arc::new(Mutex::new(Vec::with_capacity(TAKE)));
    let half = Arc::new(Mutex::new(Vec::with_capacity(TAKE)));
    let _ = plain_take(
        assets::fixed_constant_wav_cd_half_44100(),
        vec![Echo::probe(&unity)],
    )
    .await;
    let trimmed = DeckMixSettings::builder()
        .trim(Trim::checked(0.5).expect("half is a trim"))
        .build();
    let _ = take(
        deck(vec![Echo::probe(&half)], trimmed).await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        Vec::new(),
        None,
        TAKE,
    )
    .await;
    let unity = unity.lock().clone();
    let half = half.lock().clone();
    assert!(unity.iter().any(|sample| *sample != 0.0));
    let scaled: Vec<f32> = unity.iter().map(|sample| sample * 0.5).collect();
    assert_same(&half, &scaled, "the effect hears the trimmed mix");
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_observes_the_slot_gain_program_at_its_frame() {
    use kithara::play::{CurveShape, ParameterKnot, SlotGainProgram};

    let harness = deck(
        vec![fx_slot(|| Box::new(Curve(|sample| sample * sample)))],
        DeckMixSettings::default(),
    )
    .await;
    send(&harness, When::Next, wet_units(1)).await;
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let warm = render(&harness, LEAD).await;
    assert!(
        warm[warm.len() - CALLBACK * CHANNELS..]
            .iter()
            .all(|sample| *sample == 0.25)
    );
    let item = harness.player().current().expect("sounding item").id;
    let offset = LEAD + 37;
    let start = harness.host().position() + u64::try_from(offset).expect("gain offset");
    let start = SessionFrame::new(i64::try_from(start).expect("gain frame"));
    let program = SlotGainProgram::new(vec![
        ParameterKnot::new(start, 0.5, CurveShape::HOLD).expect("half amplitude"),
    ])
    .expect("constant slot gain program");
    harness
        .with_queue(move |queue| queue.gain_program(item, program))
        .await
        .expect("the slot takes the gain program");
    let output = render(&harness, LEAD + 2 * CALLBACK).await;
    for (index, frame) in output.as_chunks::<CHANNELS>().0.iter().enumerate() {
        let expected = if index < offset { 0.25_f32 } else { 0.0625_f32 };
        assert!(
            frame
                .iter()
                .all(|sample| sample.to_bits() == expected.to_bits()),
            "slot gain reaches the nonlinear FX at capture frame {index}"
        );
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn deck_chain_fader_zero_leaves_fx_input_and_silences_output() {
    let open = Arc::new(Mutex::new(Vec::with_capacity(TAKE)));
    let closed = Arc::new(Mutex::new(Vec::with_capacity(TAKE)));
    let sounded = plain_take(
        assets::fixed_constant_wav_cd_half_44100(),
        vec![Echo::probe(&open)],
    )
    .await;
    let down = DeckMixSettings::builder()
        .volume(kithara::signal::FaderValue::from(0.0))
        .build();
    let silent = take(
        deck(vec![Echo::probe(&closed)], down).await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        Vec::new(),
        None,
        TAKE,
    )
    .await;
    assert!(sounded.iter().any(|sample| *sample != 0.0));
    assert!(
        silent.iter().all(|sample| *sample == 0.0),
        "a closed fader silences the deck"
    );
    assert_same(
        &closed.lock(),
        &open.lock(),
        "the fader leaves the effect's input alone",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_units_that_stay_off_are_transparent() {
    let none = take(
        deck(Vec::new(), DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(LEAD + 1000),
        TAKE,
    )
    .await;
    let off = take(
        deck(
            vec![
                fx_slot(|| Box::new(Echo::new(ECHO))),
                fx_slot(|| Box::new(Curve(|sample| -sample))),
            ],
            DeckMixSettings::default(),
        )
        .await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(LEAD + 1000),
        TAKE,
    )
    .await;
    assert!(none.iter().any(|sample| *sample != 0.0));
    assert_eq!(
        none.iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        off.iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        "units off since the deck was built leave it bit for bit"
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_units_run_in_order() {
    let dry = plain_take(assets::fixed_constant_wav_cd_fifth_1323000(), Vec::new()).await;
    let fx = plain_take(
        assets::fixed_constant_wav_cd_fifth_1323000(),
        vec![
            fx_slot(|| Box::new(Curve(|sample| sample * 0.5))),
            fx_slot(|| Box::new(Curve(|sample| sample * sample))),
        ],
    )
    .await;
    let halved = wet(&mut Curve(|sample| sample * 0.5), &dry);
    let expected = wet(&mut Curve(|sample| sample * sample), &halved);
    let reversed = wet(
        &mut Curve(|sample| sample * 0.5),
        &wet(&mut Curve(|sample| sample * sample), &dry),
    );
    assert_ne!(expected, reversed, "the two effects do not commute");
    assert_same(&fx, &expected, "unit 2 runs on unit 1's output");
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_one_state_across_queue_crossfade() {
    let dry = crossfade_take(Vec::new()).await;
    let fx = crossfade_take(vec![fx_slot(|| Box::new(Echo::new(ECHO)))]).await;
    assert!(
        dry.iter().any(|sample| *sample > 0.2 && *sample < 0.5),
        "the take spans the whole queue crossfade"
    );
    assert_same(
        &fx,
        &wet(&mut Echo::new(ECHO), &dry),
        "one echo state runs over the faded sum of both tracks",
    );
}

async fn crossfade_take(fx: Vec<FxSlot>) -> Vec<f32> {
    const CROSSFADE_TAKE: usize = 49_152;

    let units = fx.len();
    let harness = deck(fx, DeckMixSettings::default()).await;
    if units > 0 {
        set_up(&harness, wet_units(units)).await;
    }
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let next = harness
        .with_queue(|queue| {
            queue
                .append(TrackSource::Uri(asset_source(
                    &assets::fixed_constant_wav_cd_fifth_1323000(),
                )))
                .expect("append the incoming track")
        })
        .await;
    let mut take = render(&harness, LEAD).await;
    kithara_integration_tests::waits::wait_for_loader_done(
        harness.player(),
        next,
        Duration::from_secs(30),
    )
    .await
    .expect("the incoming track loads");
    take.extend_from_slice(&render(&harness, CROSSFADE_TAKE - LEAD).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_stop_rings_out() {
    const PAUSE: usize = LEAD + 2000;

    let dry = take(
        deck(Vec::new(), DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(PAUSE),
        TAKE,
    )
    .await;
    let fx = take(
        deck(
            vec![fx_slot(|| Box::new(Echo::new(ECHO)))],
            DeckMixSettings::default(),
        )
        .await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        Vec::new(),
        Some(PAUSE),
        TAKE,
    )
    .await;
    let silent = dry
        .chunks(CHANNELS)
        .rposition(|frame| frame != [0.0; 2])
        .expect("the dry take sounds")
        + 1;
    assert!(
        fx[silent * CHANNELS..].iter().any(|sample| *sample != 0.0),
        "the echo sounds after the deck's slots stop"
    );
    assert!(
        fx[(silent + ECHO) * CHANNELS..]
            .iter()
            .all(|sample| *sample == 0.0),
        "the deck falls silent once the echo is spent"
    );
    assert_same(
        &fx,
        &wet(&mut Echo::new(ECHO), &dry),
        "the stopped deck rings its echo out",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_reverb_wash_outlives_stop() {
    use kithara::effects::reverb::{Decay, Reverb, ReverbConfig};
    use kithara_test_utils::bufpool::pools;

    const PAUSE: usize = LEAD + 2000;

    let config = ReverbConfig::builder().decay(Decay::MIN).build();
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("fixture rate");
    let reverb = move || {
        Reverb::new(rate, rate, config, &pools()).expect("prepared reverb fits the test pool")
    };
    let dry = take(
        deck(Vec::new(), DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(PAUSE),
        TAKE,
    )
    .await;
    let fx = take(
        deck(vec![Arc::new(config)], DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        Vec::new(),
        Some(PAUSE),
        TAKE,
    )
    .await;
    let silent = dry
        .chunks(CHANNELS)
        .rposition(|frame| frame != [0.0; 2])
        .expect("the dry take sounds")
        + 1;
    assert!(
        fx[silent * CHANNELS..]
            .iter()
            .any(|sample| sample.abs() > 1e-6),
        "the reverb wash sounds after the deck's slots stop"
    );
    assert_same(
        &fx,
        &wet(&mut reverb(), &dry),
        "the stopped deck preserves the reverb's wet tail",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_fader_cuts_tail() {
    const PAUSE: usize = LEAD + 2000;
    const DOWN: usize = PAUSE + 1000;
    const UP: usize = DOWN + 4000;
    const LONG: usize = ECHO * 4;

    let dry = take(
        deck(Vec::new(), DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(PAUSE),
        TAKE,
    )
    .await;
    let tail = wet(&mut Echo::new(LONG), &dry);
    let harness = deck(
        vec![fx_slot(|| Box::new(Echo::new(LONG)))],
        DeckMixSettings::default(),
    )
    .await;
    set_up(&harness, wet_units(1)).await;
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let mut fx = render(&harness, PAUSE).await;
    harness.with_queue(QueueControl::pause).await;
    fx.extend(render(&harness, DOWN - PAUSE).await);
    harness.set_volume(0.0).await.expect("the fader goes down");
    fx.extend(render(&harness, UP - DOWN).await);
    harness.set_volume(1.0).await.expect("the fader comes up");
    fx.extend(render(&harness, TAKE - UP).await);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;

    let ramp = ramp();
    let closed = (DOWN + ramp) * CHANNELS..UP * CHANNELS;
    assert!(
        tail[closed.clone()].iter().any(|sample| *sample != 0.0),
        "the echo rings while the fader is down"
    );
    assert!(
        fx[closed].iter().all(|sample| *sample == 0.0),
        "a closed fader silences the tail"
    );
    assert_same(
        &fx[..DOWN * CHANNELS],
        &tail[..DOWN * CHANNELS],
        "the open fader sounds the tail",
    );
    assert_same(
        &fx[(UP + ramp) * CHANNELS..],
        &tail[(UP + ramp) * CHANNELS..],
        "the echo kept running under the closed fader",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_change_lands_on_its_frame() {
    let regular = partitioned_take(&[CALLBACK]).await;
    let irregular = partitioned_take(&[37, 64, 13, 50, 1, 63]).await;
    let unchanged = plain_take(
        assets::fixed_constant_wav_cd_half_44100(),
        vec![fx_slot(|| Box::new(Clock::default()))],
    )
    .await;
    let dry = plain_take(assets::fixed_constant_wav_cd_half_44100(), Vec::new()).await;
    assert_eq!(
        regular
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        irregular
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        "the change renders the same in any block partition"
    );
    let first = regular
        .iter()
        .zip(&unchanged)
        .position(|(changed, unchanged)| changed != unchanged)
        .map(|sample| sample / CHANNELS);
    assert_eq!(first, Some(DRY_AT), "the change takes effect on its frame");
    let settled = DRY_AT
        + regular[DRY_AT * CHANNELS..]
            .as_chunks::<CHANNELS>()
            .0
            .iter()
            .zip(dry[DRY_AT * CHANNELS..].as_chunks::<CHANNELS>().0)
            .position(|(changed, dry)| changed == dry)
            .expect("the unit settles dry");
    assert!(
        settled <= DRY_AT + transition(),
        "the unit closes within its transition, on frame {settled}"
    );
    assert_same(
        &regular[settled * CHANNELS..WET_AT * CHANNELS],
        &dry[settled * CHANNELS..WET_AT * CHANNELS],
        "the dry unit passes its input through",
    );
    let skipped = (WET_AT - DRY_AT - transition()) * CHANNELS;
    let wet = (WET_AT + transition()) * CHANNELS;
    assert_same(
        &regular[wet..],
        &unchanged[wet - skipped..unchanged.len() - skipped],
        "the effect with no tail sat out exactly the frames its unit was closed",
    );
}

async fn partitioned_take(blocks: &[usize]) -> Vec<f32> {
    let harness = deck(
        vec![fx_slot(|| Box::new(Clock::default()))],
        DeckMixSettings::default(),
    )
    .await;
    set_up(&harness, wet_units(1)).await;
    let harness = load_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    let base = harness.host().position();
    let mut output = render(&harness, LEAD).await;
    for (offset, value) in [(DRY_AT, RouteKnob::DEFAULT), (WET_AT, RouteKnob::MAX)] {
        send(&harness, at(base, offset), route_to(0, value)).await;
    }
    let mut rendered = LEAD;
    for &block in blocks.iter().cycle() {
        if rendered >= TAKE {
            break;
        }
        let block = block.min(TAKE - rendered);
        output.extend(render(&harness, block).await);
        rendered += block;
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    output
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_missing_unit_refuses_batch() {
    let echoed = plain_take(
        assets::fixed_constant_wav_cd_half_44100(),
        vec![fx_slot(|| Box::new(Echo::new(ECHO)))],
    )
    .await;
    let refused = take(
        deck(
            vec![fx_slot(|| Box::new(Echo::new(ECHO)))],
            DeckMixSettings::default(),
        )
        .await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        vec![(
            LEAD + 500,
            vec![
                DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::DEFAULT,
                },
                DeckFxChange::Route {
                    unit: 2,
                    value: RouteKnob::MAX,
                },
            ],
        )],
        None,
        TAKE,
    )
    .await;
    assert_same(
        &refused,
        &echoed,
        "a batch naming a unit the deck lacks changes no unit",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_delay_echoes_outlive_deck_stop() {
    const PAUSE: usize = LEAD + 2000;
    const FRAMES: usize = 2 * TAKE;

    let dry = take(
        deck(Vec::new(), DeckMixSettings::default()).await,
        assets::fixed_constant_wav_cd_half_44100(),
        Vec::new(),
        Vec::new(),
        Some(PAUSE),
        FRAMES,
    )
    .await;
    let fx = take(
        deck(
            vec![Arc::new(delay_config(DELAY))],
            DeckMixSettings::default(),
        )
        .await,
        assets::fixed_constant_wav_cd_half_44100(),
        wet_units(1),
        Vec::new(),
        Some(PAUSE),
        FRAMES,
    )
    .await;
    let tail = wet(&mut feedback_delay(DELAY), &dry);
    let silent = dry
        .chunks(CHANNELS)
        .rposition(|frame| frame != [0.0; 2])
        .expect("the dry take sounds")
        + 1;
    let written = tail[DELAY * CHANNELS..]
        .chunks(CHANNELS)
        .rposition(|frame| frame.iter().any(|sample| sample.abs() > FLOOR))
        .expect("the delay writes its echoes")
        + 1;
    let spent = (written + delay_window()) * CHANNELS;
    assert!(
        spent + CALLBACK * CHANNELS < fx.len(),
        "the takes outlast the delay reporting its tail spent"
    );
    assert!(
        fx[silent * CHANNELS..].iter().any(|sample| *sample != 0.0),
        "the echoes sound after the deck's slots stop"
    );
    assert_same(
        &fx[..spent],
        &tail[..spent],
        "the stopped deck rings its echoes out on their frames and at their levels",
    );
    assert!(
        tail[spent..].iter().all(|sample| sample.abs() <= FLOOR),
        "the delay reports its tail spent only under -120 dBFS"
    );
    assert!(
        fx[spent + CALLBACK * CHANNELS..]
            .iter()
            .all(|sample| *sample == 0.0),
        "the deck falls silent within a callback of the delay reporting its tail spent"
    );
}

struct ParameterGain {
    parameters: [FxParamDescriptor; 1],
    gain: f64,
}

impl ParameterGain {
    fn new() -> Self {
        Self {
            parameters: [FxParamDescriptor::checked(
                0.0..=1.0,
                FxParamUnit::Ratio,
                Some(FxParamMapping::Linear),
            )
            .expect("finite gain domain")],
            gain: 0.75,
        }
    }
}

impl DeckEffect for ParameterGain {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = (f64::from(*sample) * self.gain)
                    .to_f32()
                    .expect("bounded gain output fits f32");
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, change: FxParamChange) {
        self.gain = change.value;
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

async fn take_slot_params(
    h: OfflinePlayer,
    asset: Asset,
    setup: Vec<DeckFxChange>,
    timed: Vec<(usize, Vec<kithara::play::FxSlotChange>)>,
    frames: usize,
) -> Vec<f32> {
    set_up(&h, setup).await;
    let h = load_source(h, asset_source(&asset).into()).await;
    let (base, mut out) = (h.host().position(), render(&h, LEAD).await);
    for (off, changes) in timed {
        h.host().fx(at(base, off), changes).await.expect("fx");
    }
    out.extend(render(&h, frames - out.len() / CHANNELS).await);
    assert_eq!(h.metrics().underruns(), 0);
    h.close().await;
    out
}

async fn refuse_slot_take(
    units: Vec<FxSlot>,
    asset: Asset,
    ok: kithara::play::FxSlotChange,
    invalid: &[kithara::play::FxSlotChange],
) -> Vec<f32> {
    let h = deck(units, DeckMixSettings::default()).await;
    set_up(&h, wet_units(2)).await;
    let h = load_source(h, asset_source(&asset).into()).await;
    let (base, mut out) = (h.host().position(), render(&h, LEAD).await);
    for (idx, &bad) in invalid.iter().enumerate() {
        let res = h
            .host()
            .fx(at(base, LEAD + 500 + idx * 1000), vec![ok, bad])
            .await;
        assert!(matches!(res, Err(kithara::play::PlayError::FxSlot(_))));
    }
    out.extend(render(&h, TAKE - out.len() / CHANNELS).await);
    assert_eq!(h.metrics().underruns(), 0);
    h.close().await;
    out
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_mismatched_param_refuses_batch() {
    use kithara::{
        effects::FxSlotParam,
        play::{FxSlotAddress::Rack, FxSlotChange},
    };
    use kithara_integration_tests::offline::fx_slot_with_params;

    let units = || -> Vec<FxSlot> {
        let descriptor = ParameterGain::new().parameters[0].clone();
        let params = vec![FxSlotParam::checked(descriptor, 0.75).expect("initial gain")];
        let gain = || -> Box<dyn DeckEffect> {
            let mut gain = ParameterGain::new();
            let parameters = gain.parameters().to_vec();
            for rate in [44_100, 96_000, 768_000] {
                gain.update_sample_rate(NonZeroU32::new(rate).expect("test rate"));
                assert_eq!(gain.parameters(), parameters.as_slice());
            }
            Box::new(gain)
        };
        vec![
            fx_slot(|| Box::new(Curve(|sample| sample * 0.5))),
            fx_slot_with_params(params, gain),
        ]
    };
    let asset = assets::signal_wav_sine440_1s;
    let expected = plain_take(asset(), units()).await;
    let valid = take_slot_params(
        deck(units(), DeckMixSettings::default()).await,
        asset(),
        wet_units(2),
        vec![(LEAD + 500, vec![FxSlotChange::new(Rack(1), 0, 0.25)])],
        TAKE,
    )
    .await;
    assert_eq!(
        valid
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .map(|i| i / CHANNELS),
        Some(LEAD + 500),
        "a declared parameter reaches its effect on its frame",
    );
    let refused = refuse_slot_take(
        units(),
        asset(),
        FxSlotChange::new(Rack(1), 0, 0.25),
        &[
            FxSlotChange::new(Rack(1), 1, 0.25),
            FxSlotChange::new(Rack(1), 0, 2.0),
            FxSlotChange::new(Rack(1), 0, f64::NAN),
            FxSlotChange::new(Rack(2), 0, 0.25),
        ],
    )
    .await;
    assert_same(
        &refused,
        &expected,
        "a mismatched parameter changes neither unit",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_delay_mismatched_param_refuses_batch() {
    use kithara::play::{FxSlotAddress::Rack, FxSlotChange};

    let units = || -> Vec<FxSlot> {
        vec![
            fx_slot(|| Box::new(Echo::new(ECHO))),
            Arc::new(delay_config(DELAY)),
        ]
    };
    let gain = f64::from(f32::from(Feedback::MAX));
    let kept = plain_take(assets::metronome_sine_wav_full(), units()).await;
    let refused = refuse_slot_take(
        units(),
        assets::metronome_sine_wav_full(),
        FxSlotChange::new(Rack(1), 1, 0.1),
        &[
            FxSlotChange::new(Rack(0), 1, gain),
            FxSlotChange::new(Rack(1), 0, f64::from(delay_time(DELAY_CAPACITY + 1))),
            FxSlotChange::new(Rack(1), 3, gain),
            FxSlotChange::new(Rack(1), 2, f64::NAN),
        ],
    )
    .await;
    assert_same(
        &refused,
        &kept,
        "every invalid descriptor change refuses its whole batch",
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_chorus_follows_audio_time() {
    use kithara::{
        effects::chorus::{Chorus, ChorusConfig, Depth, Rate},
        play::{FxSlotAddress::Rack, FxSlotChange},
    };

    const CHANGE_AT: usize = LEAD + 1000 + 37;

    let asset = assets::sine_wav_a440_2s;
    let make_chorus = || {
        Chorus::new(
            NonZeroU32::new(SAMPLE_RATE).expect("fixture rate"),
            NonZeroU32::new(96_000).expect("max rate"),
            ChorusConfig::default(),
            &pools(),
        )
        .expect("prepared chorus fits test pools")
    };
    let make_changes = || {
        vec![
            FxSlotChange::new(Rack(0), 1, f64::from(Rate::MAX)),
            FxSlotChange::new(Rack(0), 2, f64::from(Depth::MAX)),
        ]
    };

    let dry = plain_take(asset(), Vec::new()).await;
    let unchanged = plain_take(asset(), vec![Arc::new(ChorusConfig::default())]).await;
    let regular = take_slot_params(
        deck(
            vec![Arc::new(ChorusConfig::default())],
            DeckMixSettings::default(),
        )
        .await,
        asset(),
        wet_units(1),
        vec![(CHANGE_AT, make_changes())],
        TAKE,
    )
    .await;

    let harness = deck(
        vec![Arc::new(ChorusConfig::default())],
        DeckMixSettings::default(),
    )
    .await;
    set_up(&harness, wet_units(1)).await;
    let harness = load_source(harness, asset_source(&asset()).into()).await;
    let base = harness.host().position();
    let mut irregular = render(&harness, LEAD).await;
    harness
        .host()
        .fx(at(base, CHANGE_AT), make_changes())
        .await
        .expect("host accepts timed chorus slot changes");
    let mut rendered = LEAD;
    for &block in [37, 64, 13, 50, 1, 63].iter().cycle() {
        if rendered >= TAKE {
            break;
        }
        let block = block.min(TAKE - rendered);
        irregular.extend(render(&harness, block).await);
        rendered += block;
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;

    let mut reference = make_chorus();
    // The setup callback opens INSERT on silence and advances the chorus phase.
    let _ = wet(&mut reference, &vec![0.0; transition() * CHANNELS]);
    let mut expected_wet = wet(&mut reference, &dry[..CHANGE_AT * CHANNELS]);
    reference
        .set(FxParamChange {
            index: 1,
            value: f64::from(Rate::MAX),
        })
        .expect("valid max rate");
    reference
        .set(FxParamChange {
            index: 2,
            value: f64::from(Depth::MAX),
        })
        .expect("valid max depth");
    expected_wet.extend(wet(&mut reference, &dry[CHANGE_AT * CHANNELS..]));

    assert_eq!(
        regular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        irregular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        "chorus output is bit-identical regardless of block partition"
    );
    assert_same(
        &regular,
        &expected_wet,
        "regular chorus matches the standalone reference",
    );
    assert_eq!(
        regular[..CHANGE_AT * CHANNELS]
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>(),
        unchanged[..CHANGE_AT * CHANNELS]
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>(),
        "before CHANGE_AT the chorus output matches the unchanged take"
    );
    let first_diff_frame = regular
        .as_chunks::<CHANNELS>()
        .0
        .iter()
        .zip(unchanged.as_chunks::<CHANNELS>().0)
        .position(|(r, u)| r[0].to_bits() != u[0].to_bits() || r[1].to_bits() != u[1].to_bits());
    assert_eq!(
        first_diff_frame,
        Some(CHANGE_AT),
        "the chorus diverges from unchanged right at CHANGE_AT"
    );
    assert!(
        regular
            .as_chunks::<2>()
            .0
            .iter()
            .any(|frame| frame[0].to_bits() != frame[1].to_bits()),
        "stereo phase separation: left and right channels differ"
    );
    assert!(
        regular.iter().all(|s| s.is_finite()),
        "chorus output is finite"
    );
    assert!(
        regular.iter().any(|s| s.abs() > FLOOR),
        "chorus output is not silent"
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_phaser_follows_audio_time() {
    use kithara::{
        effects::phaser::{Depth, Phaser, PhaserConfig, Rate},
        play::{FxSlotAddress::Rack, FxSlotChange},
    };

    const CHANGE_AT: usize = LEAD + 1000 + 37;

    let asset = assets::sine_wav_a440_2s;
    let rack = || -> Vec<FxSlot> { vec![Arc::new(PhaserConfig::default())] };
    let make_changes = || {
        vec![
            FxSlotChange::new(Rack(0), 0, f64::from(Rate::MAX)),
            FxSlotChange::new(Rack(0), 1, f64::from(Depth::MAX)),
        ]
    };

    let dry = plain_take(asset(), Vec::new()).await;
    let unchanged = plain_take(asset(), rack()).await;
    let regular = take_slot_params(
        deck(rack(), DeckMixSettings::default()).await,
        asset(),
        wet_units(1),
        vec![(CHANGE_AT, make_changes())],
        TAKE,
    )
    .await;

    let harness = deck(rack(), DeckMixSettings::default()).await;
    set_up(&harness, wet_units(1)).await;
    let harness = load_source(harness, asset_source(&asset()).into()).await;
    let base = harness.host().position();
    let mut irregular = render(&harness, LEAD).await;
    harness
        .host()
        .fx(at(base, CHANGE_AT), make_changes())
        .await
        .expect("host accepts timed phaser slot changes");
    let mut rendered = LEAD;
    for &block in [37, 64, 13, 50, 1, 63].iter().cycle() {
        if rendered >= TAKE {
            break;
        }
        let block = block.min(TAKE - rendered);
        irregular.extend(render(&harness, block).await);
        rendered += block;
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;

    let mut reference = Phaser::new(
        NonZeroU32::new(SAMPLE_RATE).expect("fixture rate"),
        NonZeroU32::new(96_000).expect("max rate"),
        PhaserConfig::default(),
    )
    .expect("prepared phaser");
    // The setup callback opens INSERT on silence; the phaser LFO advances through it.
    let _ = wet(&mut reference, &vec![0.0; transition() * CHANNELS]);
    let mut expected_wet = wet(&mut reference, &dry[..CHANGE_AT * CHANNELS]);
    for change in [(0, f64::from(Rate::MAX)), (1, f64::from(Depth::MAX))] {
        reference
            .set(FxParamChange {
                index: change.0,
                value: change.1,
            })
            .expect("valid timed change");
    }
    expected_wet.extend(wet(&mut reference, &dry[CHANGE_AT * CHANNELS..]));

    assert_eq!(
        regular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        irregular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        "phaser output is bit-identical regardless of block partition"
    );
    assert_same(
        &regular,
        &expected_wet,
        "regular phaser matches the standalone reference",
    );
    let first_diff_frame = regular
        .as_chunks::<CHANNELS>()
        .0
        .iter()
        .zip(unchanged.as_chunks::<CHANNELS>().0)
        .position(|(r, u)| r[0].to_bits() != u[0].to_bits() || r[1].to_bits() != u[1].to_bits());
    assert_eq!(
        first_diff_frame,
        Some(CHANGE_AT),
        "the phaser diverges from unchanged right at CHANGE_AT"
    );
    assert!(
        regular
            .as_chunks::<2>()
            .0
            .iter()
            .any(|frame| frame[0].to_bits() != frame[1].to_bits()),
        "quadrature LFO separates left and right"
    );
    assert!(
        regular.iter().all(|s| s.is_finite()) && regular.iter().any(|s| s.abs() > FLOOR),
        "phaser output is finite and audible"
    );
}

#[kithara::test(tokio, platform = all)]
async fn deck_fx_spectral_delay_follows_audio_time() {
    use kithara::{
        effects::spectral::{Longest, SpectralDelay, SpectralDelayConfig, Tilt},
        play::{FxSlotAddress::Rack, FxSlotChange},
    };

    const CHANGE_AT: usize = LEAD + 1000 + 37;
    const FFT_FRAMES: usize = 2048;
    const INITIAL_SECONDS: f64 = 0.025;
    const CHANGED_SECONDS: f64 = 0.05;

    let asset = assets::sine_wav_a440_2s;
    let config = || {
        SpectralDelayConfig::builder()
            .longest(Longest::checked(INITIAL_SECONDS).expect("short fixture delay"))
            .build()
            .expect("fixture delay fits history")
    };
    let rack = || -> Vec<FxSlot> { vec![Arc::new(config())] };
    let make_delay = || {
        SpectralDelay::new(
            NonZeroU32::new(SAMPLE_RATE).expect("fixture rate"),
            NonZeroU32::new(96_000).expect("max rate"),
            config(),
            &pools(),
        )
        .expect("prepared spectral delay fits test pools")
    };
    let make_changes = || {
        vec![
            FxSlotChange::new(Rack(0), 0, CHANGED_SECONDS),
            FxSlotChange::new(Rack(0), 1, f64::from(f32::from(Tilt::MAX))),
            FxSlotChange::new(Rack(0), 2, f64::from(f32::from(Feedback::MAX))),
        ]
    };

    let dry = plain_take(asset(), Vec::new()).await;
    let unchanged = plain_take(asset(), rack()).await;
    let regular = take_slot_params(
        deck(rack(), DeckMixSettings::default()).await,
        asset(),
        wet_units(1),
        vec![(CHANGE_AT, make_changes())],
        TAKE,
    )
    .await;

    let harness = deck(rack(), DeckMixSettings::default()).await;
    set_up(&harness, wet_units(1)).await;
    let harness = load_source(harness, asset_source(&asset()).into()).await;
    let base = harness.host().position();
    let mut irregular = render(&harness, LEAD).await;
    harness
        .host()
        .fx(at(base, CHANGE_AT), make_changes())
        .await
        .expect("host accepts timed spectral delay slot changes");
    let mut rendered = LEAD;
    for &block in [37, 64, 13, 50, 1, 63].iter().cycle() {
        if rendered >= TAKE {
            break;
        }
        let block = block.min(TAKE - rendered);
        irregular.extend(render(&harness, block).await);
        rendered += block;
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;

    let mut reference = make_delay();
    assert_eq!(
        reference.latency(),
        FFT_FRAMES,
        "spectral delay latency is one analysis window"
    );
    let _ = wet(&mut reference, &vec![0.0; transition() * CHANNELS]);
    let mut expected_wet = wet(&mut reference, &dry[..CHANGE_AT * CHANNELS]);
    for change in [
        (0, CHANGED_SECONDS),
        (1, f64::from(f32::from(Tilt::MAX))),
        (2, f64::from(f32::from(Feedback::MAX))),
    ] {
        DeckEffect::set(
            &mut reference,
            FxParamChange {
                index: change.0,
                value: change.1,
            },
        );
    }
    expected_wet.extend(wet(&mut reference, &dry[CHANGE_AT * CHANNELS..]));

    assert_eq!(
        regular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        irregular.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
        "spectral delay output is bit-identical regardless of block partition"
    );
    assert_same(
        &regular,
        &expected_wet,
        "regular spectral delay matches the standalone reference",
    );
    assert_eq!(
        regular[..CHANGE_AT * CHANNELS]
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>(),
        unchanged[..CHANGE_AT * CHANNELS]
            .iter()
            .map(|s| s.to_bits())
            .collect::<Vec<_>>(),
        "before CHANGE_AT the spectral delay output matches the unchanged take"
    );
    let first_diff_frame = regular
        .as_chunks::<CHANNELS>()
        .0
        .iter()
        .zip(unchanged.as_chunks::<CHANNELS>().0)
        .position(|(r, u)| r[0].to_bits() != u[0].to_bits() || r[1].to_bits() != u[1].to_bits());
    assert!(
        first_diff_frame
            .is_some_and(|frame| (CHANGE_AT..=CHANGE_AT + FFT_FRAMES / 4).contains(&frame)),
        "the spectral delay changes within one analysis hop after CHANGE_AT: {first_diff_frame:?}"
    );
    assert!(
        regular.iter().all(|s| s.is_finite()),
        "spectral delay output is finite"
    );
    assert!(
        regular.iter().any(|s| s.abs() > FLOOR),
        "spectral delay output is not silent"
    );
}
