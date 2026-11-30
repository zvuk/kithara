#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara::{
    assets::{AssetStore, StorageBackend},
    host::{
        HostConfig, HostOwned, HostSettings, HostSettingsChange, HostSettingsControl,
        MetronomeConfigControl, Tap,
    },
    platform::time::{self, Duration},
    play::{
        CrossfaderGain, CurveShape, DeckMixSettingsChange, DeckParameter, DeckProgram,
        ParameterKnot, PlayError, PlayWorker, PlayWorkerConfig, ResourcePrep, SessionDuckingMode,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueError, QueueSettings, TrackSource, Transition},
    signal::SessionFrame,
};
use kithara_command::When;
use kithara_config::Configure;
use kithara_integration_tests::{
    audio_artifact::{AudioArtifactTap, artifact_label},
    offline::{OfflineHostHarness, asset_source},
};
use kithara_test_fixtures::{
    analysis_beat_fixtures::sine_440_long, asset::Asset, assets, signal::peak,
};
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
};
use num_traits::AsPrimitive;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const SETTLE_BLOCKS: usize = 60;
const MEASURE_BLOCKS: usize = 15;
const TOL: f32 = 2.0e-3;
const CEILING: f32 = 0.98;
const CHANNELS: usize = 2;
/// Frames into a block a timed ducking change lands on.
const DUCK_OFFSET_FRAMES: u64 = 400;
/// Blocks each ducking of a listening take sounds for: two bars at the
/// 120 BPM a Host never given a tempo counts.
const TAKE_BLOCKS: usize = 345;
/// The share of the session output `Soft` ducking leaves: 16 dB down.
const SOFT_DUCKED: f32 = 0.16;
/// The share of the session output `Hard` ducking leaves: 28 dB down.
const HARD_DUCKED: f32 = 0.04;
/// More parts than a deck's ring holds between two blocks.
const RING_OVERFILL: usize = 64;

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn removing_a_non_last_offline_deck_settles_without_render_and_preserves_the_survivor(
    constant_two: Asset,
) {
    let mut harness = MixHarness::new(2).await;
    harness
        .play(&[constant_two, assets::fixed_constant_wav_cd_fifth_1323000()])
        .await;
    assert!(
        harness.steady_peak().await > 0.1,
        "both decks sound before removal"
    );
    let removed = harness.players.remove(0);
    harness
        .host
        .with(move |host| host.remove(&removed))
        .await
        .expect("non-last removal settles without another render");
    assert_eq!(harness.players.len(), 1);
    let after = harness.steady().await;
    assert!(
        (peak(&after) - 0.2).abs() < TOL,
        "the surviving deck still renders its own signal"
    );
    harness.close().await;
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn two_decks_keep_separate_effects() {
    let cut_alone = steady_level(&[assets::fixed_constant_wav_cd_fifth_1323000()], true).await;
    let other_alone = steady_level(
        &[assets::fixed_constant_wav_cd_three_tenths_1323000()],
        false,
    )
    .await;
    let both = MixHarness::new(2).await;
    both.cut_lowest_band(0).await;
    both.play(&[
        assets::fixed_constant_wav_cd_fifth_1323000(),
        assets::fixed_constant_wav_cd_three_tenths_1323000(),
    ])
    .await;
    let mixed = both.steady().await;
    both.close().await;
    assert!(
        mixed
            .iter()
            .all(|sample| sample.to_bits() == (cut_alone + other_alone).to_bits()),
        "deck B sounds exactly as alone beside deck A's cut: {cut_alone} + {other_alone}"
    );
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn deck_fx_other_deck_is_unaffected() {
    let halved = || crate::deck_fx::insert(0, crate::deck_fx::Curve(|sample| sample * 0.5));
    let alone = MixHarness::new(1).await;
    alone.fx(0, halved()).await;
    alone
        .play(&[assets::fixed_constant_wav_cd_fifth_1323000()])
        .await;
    let fx_alone = alone.steady().await[0];
    alone.close().await;
    let other_alone = steady_level(
        &[assets::fixed_constant_wav_cd_three_tenths_1323000()],
        false,
    )
    .await;
    let both = MixHarness::new(2).await;
    both.fx(0, halved()).await;
    both.play(&[
        assets::fixed_constant_wav_cd_fifth_1323000(),
        assets::fixed_constant_wav_cd_three_tenths_1323000(),
    ])
    .await;
    let mixed = both.steady().await;
    both.close().await;
    assert!(
        mixed
            .iter()
            .all(|sample| sample.to_bits() == (fx_alone + other_alone).to_bits()),
        "deck B sounds exactly as alone beside deck A's effect: {fx_alone} + {other_alone}"
    );
}

/// Frames after the steady state a bass swap starts on, inside a block.
const SWAP_OFFSET: u64 = 100;
/// Frames a bass swap moves its low bands over.
const SWAP_FRAMES: u64 = 4096;
/// Blocks a bass swap take captures: the swap and its held end.
const SWAP_BLOCKS: usize = 12;

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn a_bass_swap_moves_each_deck_low_band_on_its_own_program() {
    let decks = [
        assets::fixed_constant_wav_cd_fifth_1323000(),
        assets::fixed_constant_wav_cd_three_tenths_1323000(),
    ];
    let out = bass_swap(&decks, &[true, false]).await;
    let into = bass_swap(&decks, &[false, true]).await;
    let both = bass_swap(&decks, &[true, true]).await;
    let ends = |take: &[f32]| (take[0], take[take.len() - 1]);
    let (out_start, out_end) = ends(&out);
    let (into_start, into_end) = ends(&into);
    assert_near(out_start, 0.2, "deck A's low band starts open");
    assert_near(out_end, 0.0, "deck A's low band ends cut");
    assert_near(into_start, 0.0, "deck B's low band starts cut");
    assert_near(into_end, 0.3, "deck B's low band ends open");
    let first = both
        .iter()
        .zip(out.iter().zip(&into))
        .position(|(both, (out, into))| both.to_bits() != (out + into).to_bits());
    assert_eq!(
        first, None,
        "each deck follows its own program beside the other's"
    );
}

/// The master output of a bass swap on two decks, the first deck's low band
/// cut from 0 dB to its minimum and the second's restored the other way over
/// the same frames. Only the decks `playing` names sound and take their program.
async fn bass_swap(decks: &[Asset], playing: &[bool]) -> Vec<f32> {
    let harness = MixHarness::new(decks.len()).await;
    let sources: Vec<_> = decks
        .iter()
        .zip(playing)
        .map(|(asset, playing)| playing.then_some(asset))
        .collect();
    harness.play_decks(&sources).await;
    let _ = harness.steady().await;
    let start = harness.host.position() + SWAP_OFFSET;
    let low = f64::from(f32::from(kithara::effects::GainDb::MIN));
    for (deck, ends) in [[0.0, low], [low, 0.0]].into_iter().enumerate() {
        if playing[deck] {
            harness.swap_band(deck, start, ends).await;
        }
    }
    let mut take = Vec::new();
    for _ in 0..SWAP_BLOCKS {
        take.extend_from_slice(&harness.render_block().await);
    }
    harness.close().await;
    let offset = usize::try_from(SWAP_OFFSET).expect("offset fits usize") * CHANNELS;
    take.split_off(offset)
}

/// The settled sample of `values` played on their own decks, the first deck's
/// lowest EQ band cut when `cut` is set.
async fn steady_level(values: &[Asset], cut: bool) -> f32 {
    let harness = MixHarness::new(values.len()).await;
    if cut {
        harness.cut_lowest_band(0).await;
    }
    harness.play(values).await;
    let steady = harness.steady().await;
    harness.close().await;
    let level = steady[0];
    assert!(
        steady
            .iter()
            .all(|sample| sample.to_bits() == level.to_bits()),
        "the deck settles on one sample value"
    );
    level
}

struct MixHarness {
    host: OfflineHostHarness<TestPools>,
    players: Vec<HostOwned<Queue<TestPools>>>,
    _store_dir: TestTempDir,
}

impl MixHarness {
    // Players are built but not started, so a level set before `play` is kept for
    // each player's first slot.
    async fn new(count: usize) -> Self {
        let pools = pools();
        let store_dir = TestTempDir::new();
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: store_dir.path().to_path_buf(),
            })
            .build();
        let sample_rate = NonZeroU32::new(SAMPLE_RATE).expect("fixture sample rate is non-zero");
        let host = OfflineHostHarness::new(
            HostConfig::offline(pools.clone())
                .settings(HostSettings::builder().sample_rate(sample_rate).build())
                .build(),
        )
        .await
        .expect("create product offline Host");
        let mut players = Vec::with_capacity(count);
        for _ in 0..count {
            let config = QueueConfig::builder()
                .store(store.clone())
                .prep(
                    ResourcePrep::builder()
                        .worker(PlayWorker::new(
                            PlayWorkerConfig::builder(pools.clone()).build(),
                        ))
                        .build(),
                )
                .settings(
                    QueueSettings::builder()
                        .crossfade(kithara::play::CrossfadeSettings {
                            duration: 0.0,
                            ..Default::default()
                        })
                        .build(),
                )
                .build();
            players.push(host.insert(Queue::new(config)).await.expect("insert deck"));
        }
        Self {
            host,
            players,
            _store_dir: store_dir,
        }
    }

    async fn cut_lowest_band(&self, deck: usize) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || player.set_eq_gain(0, f32::from(kithara::effects::GainDb::MIN)))
            .await
            .expect("the deck takes the band cut");
    }

    /// Moves `deck`'s lowest EQ band linearly `from` one dB value `to` another
    /// over [`SWAP_FRAMES`] frames from session frame `start`.
    async fn swap_band(&self, deck: usize, start: u64, [from, to]: [f64; 2]) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || {
                let layout = player.eq_layout().expect("the deck reports its EQ layout");
                let knot = |at: u64, db, shape| {
                    ParameterKnot::new(
                        SessionFrame::new(i64::try_from(at).expect("a test frame")),
                        db,
                        shape,
                    )
                    .expect("a finite dB knot")
                };
                let program = DeckProgram::new(
                    DeckParameter::EqBand { band: 0, layout },
                    vec![
                        knot(start, from, CurveShape::LINEAR),
                        knot(start + SWAP_FRAMES, to, CurveShape::HOLD),
                    ],
                )
                .expect("a low band program");
                player.deck_programs(vec![program])
            })
            .await
            .expect("the deck takes the low band program");
    }

    async fn fx(&self, deck: usize, changes: Vec<kithara::play::DeckFxChange>) {
        let player = self.players[deck].control().clone();
        self.host
            .run(move || player.fx(When::Next, changes))
            .await
            .expect("the deck takes the FX batch");
    }

    async fn set_ducking(&self, mode: SessionDuckingMode) {
        self.host
            .with(move |host| host.set_ducking(mode))
            .await
            .expect("set session ducking");
    }

    async fn play(&self, values: &[Asset]) {
        self.play_decks(&values.iter().map(Some).collect::<Vec<_>>())
            .await;
    }

    /// Plays each deck given a value; a deck given none stays empty.
    async fn play_decks(&self, values: &[Option<&Asset>]) {
        let (players, sources): (Vec<_>, Vec<_>) = self
            .players
            .iter()
            .zip(values)
            .filter_map(|(player, asset)| {
                asset.map(|asset| {
                    (
                        player.control().clone(),
                        TrackSource::Uri(asset_source(asset)),
                    )
                })
            })
            .unzip();
        let selected = self
            .host
            .run(move || {
                let mut selected = Vec::new();
                for (player, source) in players.iter().zip(sources) {
                    let id = player.append(source).expect("append PCM deck");
                    player
                        .select(id, Transition::None)
                        .expect("select PCM deck");
                    player.play();
                    selected.push((player.clone(), id));
                }
                selected
            })
            .await;
        for (player, id) in selected {
            kithara_integration_tests::waits::wait_for_loader_done(
                &player,
                id,
                Duration::from_secs(30),
            )
            .await
            .expect("PCM deck loads before the first render");
        }
    }

    // Removing every item empties the deck; the Host still holds it.
    async fn remove_all_items(&self) {
        let players: Vec<_> = self
            .players
            .iter()
            .map(|player| player.control().clone())
            .collect();
        self.host
            .run(move || {
                for player in &players {
                    player.clear().expect("the deck takes the clear");
                }
            })
            .await;
    }

    async fn apply(&self, levels: &[f32]) -> Result<(), QueueError> {
        let players: Vec<_> = self
            .players
            .iter()
            .map(|player| player.control().clone())
            .collect();
        let levels = levels.to_vec();
        self.host
            .run(move || {
                players.iter().zip(levels).try_for_each(|(player, level)| {
                    player.mix(
                        When::Next,
                        DeckMixSettingsChange::Crossfader(crossfader(level)),
                    )
                })
            })
            .await
    }

    // The Host ticks its decks ahead of the block. Paced at the block's real
    // audio duration, or the render outruns the decode worker and samples
    // underruns instead of the steady state.
    async fn render_block(&self) -> Vec<f32> {
        let block = self.host.render(BLOCK_FRAMES).await;
        let block_frames: f64 = BLOCK_FRAMES.as_();
        let budget = Duration::from_secs_f64(block_frames / f64::from(SAMPLE_RATE));
        time::sleep(budget).await;
        block
    }

    async fn steady(&self) -> Vec<f32> {
        for _ in 0..SETTLE_BLOCKS {
            let _ = self.render_block().await;
        }
        let mut out = Vec::new();
        for _ in 0..MEASURE_BLOCKS {
            out.extend_from_slice(&self.render_block().await);
        }
        out
    }

    async fn steady_peak(&self) -> f32 {
        peak(&self.steady().await)
    }

    async fn close(self) {
        let Self {
            host,
            players,
            _store_dir,
        } = self;
        drop(players);
        host.close().await;
        drop(_store_dir);
    }
}

/// Sends `player`'s deck parts until its ring refuses one, with no block
/// rendered in between; returns the refusal.
fn fill_the_deck(player: &QueueControl<TestPools>) -> Option<QueueError> {
    (0..RING_OVERFILL).find_map(|_| player.set_eq_gain(0, 0.0).err())
}

#[kithara::fixture]
fn constant_four() -> Asset {
    assets::fixed_constant_wav_cd_two_fifths_1323000()
}

#[kithara::fixture]
fn constant_three() -> Asset {
    assets::fixed_constant_wav_cd_three_tenths_1323000()
}

#[kithara::fixture]
fn constant_two() -> Asset {
    assets::fixed_constant_wav_cd_fifth_1323000()
}

#[kithara::fixture]
fn constant_quiet() -> Asset {
    assets::fixed_constant_wav_cd_tenth_1323000()
}

#[kithara::fixture]
fn constant_unity() -> Asset {
    assets::fixed_constant_wav_cd_unity_1323000()
}

fn crossfader(level: f32) -> CrossfaderGain {
    CrossfaderGain::checked(level).expect("fixture levels are crossfader gains")
}

fn assert_near(actual: f32, expected: f32, what: &str) {
    assert!(
        (actual - expected).abs() < TOL,
        "{what}: got {actual}, expected {expected}"
    );
}

#[kithara::test(tokio)]
async fn a_deck_mix_shows_once_its_mixer_applies_it() {
    let harness = MixHarness::new(1).await;
    let player = harness.players[0].control().clone();
    let mut events = player.subscribe::<kithara::play::PlayerEvent>();
    let control = player.clone();
    harness
        .host
        .run(move || {
            control
                .mix(When::Next, DeckMixSettingsChange::Volume(0.5.into()))
                .expect("send volume");
            control
                .mix(When::Next, DeckMixSettingsChange::Muted(true))
                .expect("send mute");
        })
        .await;
    assert_eq!(f32::from(player.mix_settings().volume()), 1.0);
    assert!(!player.mix_settings().muted());
    harness.render_block().await;
    assert_eq!(f32::from(player.mix_settings().volume()), 0.5);
    assert!(player.mix_settings().muted());
    assert!(matches!(
        events.try_recv().expect("volume event").event,
        kithara::play::PlayerEvent::VolumeChanged { volume: 0.5 }
    ));
    assert!(matches!(
        events.try_recv().expect("mute event").event,
        kithara::play::PlayerEvent::MuteChanged { muted: true }
    ));
    harness.close().await;
}

#[kithara::test(tokio)]
async fn an_eq_layout_and_gain_show_once_the_mixer_applies_them() {
    let harness = MixHarness::new(1).await;
    let player = harness.players[0].control().clone();
    assert_eq!(player.eq_band_count(), 10);
    assert_eq!(player.eq_gain(0), Some(0.0));
    let control = player.clone();
    harness
        .host
        .run(move || {
            control
                .set_eq_layout(kithara::effects::eq::generate_log_spaced_bands(3))
                .expect("send layout");
            control.set_eq_gain(1, -6.0).expect("send gain");
        })
        .await;
    assert_eq!(player.eq_band_count(), 10);
    assert_eq!(player.eq_gain(1), Some(0.0));
    harness.render_block().await;
    assert_eq!(player.eq_band_count(), 3);
    assert_eq!(player.eq_gain(1), Some(-6.0));
    assert_eq!(player.eq_gain(3), None);
    let control = player.clone();
    let error = harness.host.run(move || control.set_eq_gain(5, 0.0)).await;
    assert!(matches!(
        error,
        Err(QueueError::Play(PlayError::EqBandOutOfRange {
            band: 5,
            bands: 3
        }))
    ));
    let control = player.clone();
    harness
        .host
        .run(move || control.reset_eq().expect("send reset"))
        .await;
    harness.render_block().await;
    assert_eq!(player.eq_gain(1), Some(0.0));
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::two(vec![constant_four(), constant_two()], &[0.4, 0.2], &[0.5, 0.25], "two-player sum"; cfg(not(android)))]
#[case::four(
    vec![constant_four(), constant_three(), constant_two(), constant_quiet()],
    &[0.4, 0.3, 0.2, 0.1],
    &[0.5, 0.5, 0.25, 0.25],
    "four-player sum"
; cfg(not(android)))]
#[case::android_two(platform = android, vec![constant_four(), constant_two()], &[0.4, 0.2], &[0.5, 0.25], "two-player sum")]
#[case::android_four(platform = android,
    vec![constant_four(), constant_three(), constant_two(), constant_quiet()],
    &[0.4, 0.3, 0.2, 0.1],
    &[0.5, 0.5, 0.25, 0.25],
    "four-player sum"
)]
async fn players_render_exact_weighted_sum(
    #[case] sources: Vec<Asset>,
    #[case] values: &[f32],
    #[case] levels: &[f32],
    #[case] label: &str,
) {
    let harness = MixHarness::new(values.len()).await;
    harness.apply(levels).await.expect("apply mix");
    harness.play(&sources).await;

    let expected = values.iter().zip(levels).map(|(v, l)| v * l).sum();
    assert_near(harness.steady_peak().await, expected, label);
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn zeroed_players_are_silent_and_gains_are_independent(
    constant_four: Asset,
    constant_three: Asset,
    constant_two: Asset,
    constant_quiet: Asset,
) {
    let values = [constant_four, constant_three, constant_two, constant_quiet];
    let levels = [1.0, 0.0, 0.0, 0.0];

    let harness = MixHarness::new(values.len()).await;
    harness.apply(&levels).await.expect("apply mix");
    harness.play(&values).await;

    assert_near(harness.steady_peak().await, 0.4, "independent gains");
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn limiter_holds_the_ceiling_when_players_overload_the_sum() {
    let values = [(); 4].map(|()| constant_unity());
    let levels = [1.0_f32; 4];

    let raw: f32 = values.len().as_();
    assert!(
        raw > CEILING,
        "test is vacuous: unlimited sum {raw} does not reach the ceiling {CEILING}"
    );

    let harness = MixHarness::new(values.len()).await;
    harness.apply(&levels).await.expect("apply mix");
    harness.play(&values).await;

    let rendered = harness.steady().await;
    for &s in &rendered {
        assert!(
            s.abs() <= CEILING + TOL,
            "sample {s} exceeds the session limiter ceiling {CEILING}"
        );
    }
    assert_near(peak(&rendered), CEILING, "limiter holds the ceiling");
    let mut master = harness
        .host
        .attach_tap(Tap::Master, super::mix_tap::ROOMY_CAPACITY)
        .await
        .expect("tap the overloaded master chain");
    let output = harness.render_block().await;
    let tapped = master.drain();
    assert_eq!(tapped, output, "the master tap carries the limited mix");
    assert_eq!(master.drops(), 0);
    assert_near(
        peak(&tapped),
        CEILING,
        "overloaded tap is audible and bounded",
    );
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn sub_threshold_mix_passes_through_untouched(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.apply(&[1.0]).await.expect("apply mix");
    harness.play(&[constant_four]).await;

    let rendered = harness.steady().await;
    let expected = 0.4;
    assert!(
        expected < CEILING,
        "sub-threshold test must stay below the ceiling"
    );
    assert_near(peak(&rendered), expected, "sub-threshold peak");

    // Constant in, constant out: the limiter is at unity, with no gain ripple.
    for &s in &rendered {
        assert_near(s.abs(), expected, "sub-threshold sample is unmodulated");
    }
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn single_player_without_a_mix_is_unchanged(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    assert_near(
        harness.steady_peak().await,
        0.4,
        "single-player playback regressed",
    );
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn a_mix_level_outlives_clearing_the_deck(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(std::slice::from_ref(&constant_four)).await;
    harness.apply(&[0.5]).await.expect("apply mix");
    assert_near(
        harness.steady_peak().await,
        0.2,
        "level set on the playing deck",
    );

    harness.remove_all_items().await;
    harness.play(std::slice::from_ref(&constant_four)).await;
    assert_near(
        harness.steady_peak().await,
        0.2,
        "level after the deck was cleared",
    );
    harness.close().await;
}

/// Closing a player silences its deck though the Host still holds it.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn closing_a_playing_deck_silences_it(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    assert_near(harness.steady_peak().await, 0.4, "the deck plays its track");

    let player = harness.players[0].control().clone();
    harness
        .host
        .run(move || player.close())
        .await
        .expect("the deck takes the close");
    assert_near(
        harness.steady_peak().await,
        0.0,
        "a closed player's deck is silent",
    );
    harness.close().await;
}

/// A deck that refuses the clear a close sends keeps its player open and
/// playing, so a later close still silences it.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn a_refused_close_leaves_the_player_open(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    assert_near(harness.steady_peak().await, 0.4, "the deck plays its track");

    let player = harness.players[0].control().clone();
    let (refused, closed) = harness
        .host
        .run(move || (fill_the_deck(&player), player.close()))
        .await;
    assert!(
        matches!(refused, Some(QueueError::Play(PlayError::Full(_)))),
        "the deck's ring fills: {refused:?}"
    );
    assert!(
        matches!(closed, Err(QueueError::Play(PlayError::Full(_)))),
        "a full ring refuses the close: {closed:?}"
    );
    assert_near(
        harness.steady_peak().await,
        0.4,
        "the deck keeps playing its track",
    );

    let player = harness.players[0].control().clone();
    harness
        .host
        .run(move || player.close())
        .await
        .expect("the player stayed open for a later close");
    assert_near(
        harness.steady_peak().await,
        0.0,
        "the later close silences the deck",
    );
    harness.close().await;
}

/// Removing every item takes effect only when the deck takes the clear: a
/// refused clear leaves the player its track and the deck playing it.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn a_refused_clear_keeps_the_track_the_deck_plays(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    assert_near(harness.steady_peak().await, 0.4, "the deck plays its track");

    let player = harness.players[0].control().clone();
    let (refused, cleared, kept) = harness
        .host
        .run(move || {
            let refused = fill_the_deck(&player);
            let cleared = player.clear();
            (refused, cleared, player.current())
        })
        .await;
    assert!(
        matches!(refused, Some(QueueError::Play(PlayError::Full(_)))),
        "the deck's ring fills: {refused:?}"
    );
    assert!(
        matches!(cleared, Err(QueueError::Play(PlayError::Full(_)))),
        "a full ring refuses the clear: {cleared:?}"
    );
    assert!(
        kept.is_some(),
        "a refused clear leaves the player its track"
    );
    assert_near(
        harness.steady_peak().await,
        0.4,
        "the deck keeps playing its track",
    );

    harness.remove_all_items().await;
    assert_near(
        harness.steady_peak().await,
        0.0,
        "a clear the deck takes silences it",
    );
    harness.close().await;
}

#[kithara::test(tokio)]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn session_mix_does_not_mirror_player_content_volume(constant_four: Asset) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    harness.apply(&[0.5]).await.expect("apply mix");

    assert_eq!(
        f32::from(harness.players[0].mix_settings().volume()),
        1.0,
        "session mix must not mirror player content volume"
    );
    harness.close().await;
}

/// Ducking set for a frame inside a block leaves every frame of the block
/// before it as it was and lowers the output after it.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn ducking_set_for_a_frame_inside_a_block_leaves_the_frames_before_it_alone(
    constant_four: Asset,
) {
    let harness = MixHarness::new(1).await;
    harness.play(&[constant_four]).await;
    let steady = harness.steady().await;
    let undocked = steady[steady.len() - 1];
    let start = harness.host.position();
    let duck = start + u64::from(harness.host.max_block_frames().get()) + DUCK_OFFSET_FRAMES;
    let at = When::At(SessionFrame::new(
        i64::try_from(duck).expect("a test frame fits the session clock"),
    ));
    harness
        .host
        .with(move |host| host.configure(HostSettingsChange::Ducking(SessionDuckingMode::Hard), at))
        .await
        .expect("a frame ahead is reachable");
    let mut take = Vec::new();
    while harness.host.position() < duck + BLOCK_FRAMES as u64 {
        take.extend(harness.render_block().await);
    }
    harness.close().await;

    let cut = usize::try_from(duck - start).expect("frames rendered") * CHANNELS;
    assert_eq!(
        take[..cut].iter().position(|sample| *sample != undocked),
        None,
        "the frames before the duck keep the undocked {undocked}"
    );
    assert!(
        take[cut + CHANNELS..]
            .iter()
            .all(|sample| *sample < undocked),
        "the output falls after the duck's frame"
    );
}

/// Ducking lowers the whole session output to its share, `Soft` 16 dB and
/// `Hard` 28 dB down, under the Host metronome, and `Off` restores the
/// undocked level on a playing session.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn ducking_lowers_and_restores_the_session_output(sine_440_long: Vec<f32>) {
    let segment_samples = TAKE_BLOCKS * BLOCK_FRAMES * CHANNELS;
    let tone: Vec<f32> = sine_440_long.into_iter().step_by(CHANNELS).collect();
    let tone_peak = peak(&tone);
    let harness = MixHarness::new(1).await;
    let mut master = harness
        .host
        .attach_tap(Tap::Master, 2 * segment_samples)
        .await
        .expect("master tap");
    harness
        .host
        .with(|host| host.metronome().set_enabled(true))
        .await
        .expect("metronome on");
    let mut artifact = AudioArtifactTap::from_env(
        &artifact_label(),
        SAMPLE_RATE,
        u16::try_from(CHANNELS).expect("channel count"),
    )
    .expect("listening artifact");
    harness.play(&[assets::metronome_sine_wav_full()]).await;

    let mut levels = Vec::new();
    for (mode, label) in [
        (SessionDuckingMode::Off, "off"),
        (SessionDuckingMode::Soft, "soft"),
        (SessionDuckingMode::Hard, "hard"),
        (SessionDuckingMode::Off, "restored"),
    ] {
        harness.set_ducking(mode).await;
        let mut take = Vec::with_capacity(segment_samples);
        for _ in 0..TAKE_BLOCKS {
            take.extend(harness.render_block().await);
        }
        if let Some(artifact) = artifact.as_mut() {
            artifact.mark(label);
            artifact.push(&take);
        }
        let mix = master.drain();
        levels.push(peak(
            &mix[mix.len() - MEASURE_BLOCKS * BLOCK_FRAMES * CHANNELS..],
        ));
    }
    drop(artifact);
    assert_eq!(master.drops(), 0, "the master tap keeps every frame");
    harness.close().await;

    let [undocked, soft, hard, restored] = levels[..] else {
        unreachable!("four ducking levels");
    };
    assert_near(undocked, tone_peak, "undocked playback");
    assert_near(soft, undocked * SOFT_DUCKED, "soft ducking");
    assert_near(hard, undocked * HARD_DUCKED, "hard ducking");
    assert_near(restored, undocked, "ducking off restores the level");
}
