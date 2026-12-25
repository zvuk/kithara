use kithara::platform::time::Duration;
use rand::{RngExt, SeedableRng, rngs::StdRng};

use crate::user_sim::actions::Action;

/// Scripted seek sequence: 90% (Bug #5), 10% (Bug #6), 50% to EOF (Bug #7).
pub fn scripted_forward_back_end() -> Vec<Action> {
    const SCRIPTED_FORWARD_BACK_END: &[Action] = &[
        Action::SeekRatio(0.9),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.1),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    // Do not clamp ratios; Bugs #5 and #6 need tail and backward jumps.
    SCRIPTED_FORWARD_BACK_END.to_vec()
}

/// Bug #5 repro: forward seek into unbuffered tail.
pub fn seek_forward_unbuffered_repro() -> Vec<Action> {
    const SEEK_FORWARD_UNBUFFERED: &[Action] = &[
        Action::RenderFor(Duration::from_millis(500)),
        Action::SeekRatio(0.85),
        Action::RenderFor(Duration::from_millis(1500)),
    ];

    SEEK_FORWARD_UNBUFFERED.to_vec()
}

/// Bug #6 repro: backward seek into buffered data.
pub fn seek_backward_repro() -> Vec<Action> {
    const SEEK_BACKWARD: &[Action] = &[
        Action::RenderFor(Duration::from_millis(800)),
        Action::SeekRatio(0.6),
        Action::RenderFor(Duration::from_millis(1000)),
        Action::SeekRatio(0.15),
        Action::RenderFor(Duration::from_millis(1500)),
    ];

    SEEK_BACKWARD.to_vec()
}

/// Bug #7 repro: seek to 95-99% mid-decode.
pub fn seek_near_end_repro() -> Vec<Action> {
    const SEEK_NEAR_END: &[Action] = &[
        Action::RenderFor(Duration::from_millis(500)),
        Action::SeekNearEnd(0.97),
        Action::RenderFor(Duration::from_millis(800)),
    ];

    SEEK_NEAR_END.to_vec()
}

/// Repro: long play near EOF, then deep backward seek.
pub fn seek_backward_after_long_play_repro() -> Vec<Action> {
    const SEEK_BACKWARD_AFTER_LONG_PLAY: &[Action] = &[
        Action::SeekRatio(0.85),
        Action::RenderFor(Duration::from_secs(3)),
        Action::SeekRatio(0.15),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    SEEK_BACKWARD_AFTER_LONG_PLAY.to_vec()
}

/// Bug #6 variant: seek backward after natural EOF.
pub fn seek_backward_after_natural_eof_repro() -> Vec<Action> {
    const SEEK_BACKWARD_AFTER_NATURAL_EOF: &[Action] = &[
        Action::SeekNearEnd(0.97),
        Action::RenderFor(Duration::from_secs(4)),
        Action::SeekRatio(0.30),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    SEEK_BACKWARD_AFTER_NATURAL_EOF.to_vec()
}

pub fn long_play_then_seek_backward() -> Vec<Action> {
    const LONG_PLAY_THEN_SEEK_BACKWARD: &[Action] = &[
        Action::RenderFor(Duration::from_secs(30)),
        Action::SeekRatio(0.15),
        Action::RenderFor(Duration::from_secs(3)),
    ];

    LONG_PLAY_THEN_SEEK_BACKWARD.to_vec()
}

pub fn long_play_then_seek_forward() -> Vec<Action> {
    const LONG_PLAY_THEN_SEEK_FORWARD: &[Action] = &[
        Action::RenderFor(Duration::from_secs(30)),
        Action::SeekRatio(0.85),
        Action::RenderFor(Duration::from_secs(3)),
    ];

    LONG_PLAY_THEN_SEEK_FORWARD.to_vec()
}

pub fn switch_track_then_seek() -> Vec<Action> {
    const SWITCH_TRACK_THEN_SEEK: &[Action] = &[
        Action::RenderFor(Duration::from_secs(3)),
        Action::SelectAt(1),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    SWITCH_TRACK_THEN_SEEK.to_vec()
}

pub fn bounce_between_tracks_with_seeks() -> Vec<Action> {
    const BOUNCE_BETWEEN_TRACKS_WITH_SEEKS: &[Action] = &[
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_millis(800)),
        Action::SelectAt(1),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.4),
        Action::RenderFor(Duration::from_millis(800)),
        Action::SelectAt(0),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.7),
        Action::RenderFor(Duration::from_millis(800)),
        Action::SelectAt(1),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    BOUNCE_BETWEEN_TRACKS_WITH_SEEKS.to_vec()
}

pub fn long_play_then_switch_then_seek() -> Vec<Action> {
    const LONG_PLAY_THEN_SWITCH_THEN_SEEK: &[Action] = &[
        Action::RenderFor(Duration::from_secs(15)),
        Action::SelectAt(1),
        Action::SeekRatio(0.4),
        Action::RenderFor(Duration::from_secs(3)),
    ];

    LONG_PLAY_THEN_SWITCH_THEN_SEEK.to_vec()
}

/// Repro: seeks after Auto-ABR up-switch desynced the new variant decoder.
pub fn auto_abr_upswitch_then_seek_burst() -> Vec<Action> {
    const AUTO_ABR_UPSWITCH_THEN_SEEK_BURST: &[Action] = &[
        Action::RenderFor(Duration::from_secs(15)),
        Action::SeekRatio(0.50),
        Action::RenderFor(Duration::from_secs(3)),
        Action::SeekRatio(0.20),
        Action::RenderFor(Duration::from_secs(3)),
        Action::SeekRatio(0.80),
        Action::RenderFor(Duration::from_secs(3)),
        Action::SeekRatio(0.35),
        Action::RenderFor(Duration::from_secs(3)),
    ];

    AUTO_ABR_UPSWITCH_THEN_SEEK_BURST.to_vec()
}

pub fn seek_storm() -> Vec<Action> {
    const SEEK_STORM: &[Action] = &[
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_millis(300)),
        Action::SeekRatio(0.2),
        Action::RenderFor(Duration::from_millis(300)),
        Action::SeekRatio(0.7),
        Action::RenderFor(Duration::from_millis(300)),
        Action::SeekRatio(0.1),
        Action::RenderFor(Duration::from_millis(300)),
        Action::SeekRatio(0.6),
        Action::RenderFor(Duration::from_secs(2)),
    ];

    SEEK_STORM.to_vec()
}

/// Pause and Resume stay paired to satisfy `RenderFor` playing guard.
pub fn random_seed(seed: u64, len: usize) -> Vec<Action> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut out = Vec::with_capacity(len + 1);
    // Warm up so the first action sees a playing track.
    out.push(Action::RenderFor(Duration::from_millis(700)));
    for _ in 0..len {
        let pick: u8 = rng.random_range(0..10);
        match pick {
            // Use 0.05..0.90 to hit Bug #6 backward seeks after long playback.
            0..=3 => {
                let ratio: f64 = rng.random_range(0.05..0.90);
                out.push(Action::SeekRatio(ratio));
                let play_ms: u64 = rng.random_range(800..2_500);
                out.push(Action::RenderFor(Duration::from_millis(play_ms)));
            }
            4 => {
                let ratio: f64 = rng.random_range(0.95..0.99);
                out.push(Action::SeekNearEnd(ratio));
                out.push(Action::RenderFor(Duration::from_millis(800)));
            }
            5 => {
                out.push(Action::Pause);
                out.push(Action::Resume);
                let play_ms: u64 = rng.random_range(500..1_500);
                out.push(Action::RenderFor(Duration::from_millis(play_ms)));
            }
            6 => {
                let q: usize = rng.random_range(0..4);
                out.push(Action::SetQuality(q));
                out.push(Action::RenderFor(Duration::from_millis(1_000)));
            }
            7 => {
                out.push(Action::QualityAuto);
                out.push(Action::RenderFor(Duration::from_millis(1_000)));
            }
            _ => {
                let play_ms: u64 = rng.random_range(800..2_000);
                out.push(Action::RenderFor(Duration::from_millis(play_ms)));
            }
        }
    }
    out
}
