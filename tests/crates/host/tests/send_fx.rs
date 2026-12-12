#![cfg(not(target_arch = "wasm32"))]
//! The shared SEND of an FX slot as the session output hears it.

use std::num::NonZeroU32;

use kithara::{
    effects::{DeckEffect, FxParamChange, FxParamDescriptor},
    play::{DeckFxChange, RouteKnob},
    queue::{Queue, QueueConfig, QueueControl, Transition},
};
use kithara_command::When;
use kithara_integration_tests::{
    bufpool_ext::TestPools,
    offline::{
        OfflinePlayer, OfflinePlayerOptions, append_source_loaded, asset_source, fx_slot,
        host::FxSlot, play_source, render_blocks,
    },
};
use kithara_test_fixtures::assets;

use crate::deck_fx::route_to;

const SAMPLE_RATE: u32 = 44_100;
/// The level of the constant the decks play.
const LEVEL: f32 = 0.2;

/// Its wet signal is its input `line.len()` frames late; its tail is spent
/// once it has heard that many silent frames.
struct Late {
    line: Vec<f32>,
    cursor: usize,
    quiet: usize,
}

impl Late {
    fn slot(delay: usize) -> FxSlot {
        fx_slot(move || {
            Box::new(Self {
                line: vec![0.0; delay],
                cursor: 0,
                quiet: delay,
            })
        })
    }
}

impl DeckEffect for Late {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, [left, _]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for frame in 0..left.len() {
            let late = std::mem::replace(&mut self.line[self.cursor], left[frame]);
            self.cursor = (self.cursor + 1) % self.line.len();
            self.quiet = if left[frame] == 0.0 {
                self.quiet + 1
            } else {
                0
            };
            (wet_left[frame], wet_right[frame]) = (late, late);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        self.quiet >= self.line.len()
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// Its wet signal is its input times eight.
struct Loud;

impl DeckEffect for Loud {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = 8.0 * sample;
            }
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// One frame of count, exact in an `f32` far beyond any take.
const TICK: f32 = 1.0 / 65_536.0;

/// Its wet signal counts the frames it has run, so a reset, a missed frame or
/// a second instance shows in the slope of the output.
#[derive(Default)]
struct Clock(f32);

impl DeckEffect for Clock {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, _: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for (left, right) in wet_left.iter_mut().zip(wet_right) {
            self.0 += TICK;
            (*left, *right) = (self.0, self.0);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// A deck blocking on underrun with `rack` that plays the constant.
async fn constant_deck(rack: Vec<FxSlot>) -> OfflinePlayer {
    play_source(
        OfflinePlayer::with_fx_rack(
            rack,
            OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .build(),
            SAMPLE_RATE,
        )
        .await,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()).into(),
    )
    .await
}

async fn set_fx(harness: &OfflinePlayer, changes: Vec<DeckFxChange>) {
    harness
        .with_queue(move |queue| queue.fx(When::Next, changes))
        .await
        .expect("the deck takes the FX batch");
}

/// The left channel of an interleaved take.
fn left(take: &[f32]) -> Vec<f32> {
    take.iter().step_by(2).copied().collect()
}

/// After a deck sending to a delay closes its fader, its main output is gone
/// while the delayed return still sounds in the master; once the delay has
/// returned all it held, the master falls silent.
#[kithara::test(tokio, platform = all)]
async fn the_send_tail_sounds_in_the_master_after_the_deck_fader_closes() {
    const DELAY: usize = 8192;
    let take = |route: RouteKnob| async move {
        let harness = constant_deck(vec![Late::slot(DELAY)]).await;
        set_fx(&harness, route_to(0, route)).await;
        let _ = render_blocks(&harness, 2 * DELAY / 512).await;
        harness.set_volume(0.0).await.expect("the fader closes");
        let closed = left(&render_blocks(&harness, 2 * DELAY / 512).await);
        assert_eq!(harness.metrics().underruns(), 0);
        harness.close().await;
        closed
    };
    let dry = take(RouteKnob::DEFAULT).await;
    let sent = take(RouteKnob::MIN).await;
    // A fader settles well inside a delay: from then the dry deck is silent.
    let settled = DELAY / 2;
    assert!(
        dry[settled..].iter().all(|sample| *sample == 0.0),
        "the closed fader silences the deck"
    );
    assert!(
        sent[settled..DELAY - 512]
            .iter()
            .all(|sample| (sample - LEVEL).abs() <= 1e-4),
        "the delay returns what the deck sent before its fader closed"
    );
    assert!(
        sent[DELAY + settled..].iter().all(|sample| *sample == 0.0),
        "the return ends once the send has nothing left"
    );
}

/// The return joins the mix before the limiter: a loud return is held under
/// its ceiling.
#[kithara::test(tokio, platform = all)]
async fn the_limiter_holds_the_send_return_under_its_ceiling() {
    let harness = constant_deck(vec![fx_slot(|| Box::new(Loud))]).await;
    set_fx(&harness, route_to(0, RouteKnob::MIN)).await;
    let take = render_blocks(&harness, 64).await;
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    let tail = &take[take.len() / 2..];
    assert!(
        tail.iter().all(|sample| sample.abs() <= 0.98),
        "the limiter holds the master under its ceiling"
    );
    assert!(
        tail.iter().all(|sample| sample.abs() > 2.0 * LEVEL),
        "the loud return reaches the master"
    );
}

/// A second deck on the harness's session, playing the constant.
async fn second_deck(
    harness: &OfflinePlayer,
) -> (
    kithara::host::HostOwned<Queue<TestPools>>,
    QueueControl<TestPools>,
) {
    let owned = harness
        .insert(Queue::new(
            QueueConfig::builder()
                .prep(harness.resource_prep().clone())
                .build(),
        ))
        .await;
    let control = owned.control().clone();
    let id = append_source_loaded(
        harness,
        &control,
        asset_source(&assets::fixed_constant_wav_cd_fifth_1323000()),
    )
    .await;
    harness
        .run(&control, move |queue| {
            queue
                .select(id, Transition::None)
                .expect("select the constant");
            queue.play();
        })
        .await;
    (owned, control)
}

/// Two decks feed one shared send. Turning one deck's send off neither resets
/// the shared effect nor stops it serving the other deck: its count goes on
/// one tick a frame through the switch.
#[kithara::test(tokio, platform = all)]
async fn one_deck_leaving_the_shared_send_keeps_it_running_for_the_other() {
    let harness = constant_deck(vec![fx_slot(|| Box::<Clock>::default())]).await;
    let (owned, other) = second_deck(&harness).await;
    set_fx(&harness, route_to(0, RouteKnob::MIN)).await;
    harness
        .run(&other, |queue| {
            queue.fx(
                When::Next,
                route_to(0, RouteKnob::checked(-0.5).expect("a send")),
            )
        })
        .await
        .expect("the second deck sends");
    let _ = render_blocks(&harness, 8).await;
    set_fx(&harness, route_to(0, RouteKnob::DEFAULT)).await;
    let take = left(&render_blocks(&harness, 8).await);
    assert_eq!(harness.metrics().underruns(), 0);
    drop(owned);
    harness.close().await;
    assert!(
        take.iter().all(|sample| *sample > 2.0 * LEVEL),
        "both decks and the count sound"
    );
    for (frame, pair) in take.windows(2).enumerate() {
        let slope = pair[1] - pair[0];
        assert!(
            (slope - TICK).abs() <= TICK / 8.0,
            "frame {frame}: the shared count moves {slope} against one tick"
        );
    }
}
