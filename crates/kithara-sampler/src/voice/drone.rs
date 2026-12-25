use std::f64::consts::TAU;

use num_traits::AsPrimitive;

use crate::{SampleBacking, consts};

/// Two overlapping Hann-windowed grains read the resident sample around the cursor.
pub(crate) struct DroneWindow {
    window: [f32; consts::DRONE_WINDOW_FRAMES],
}

impl Default for DroneWindow {
    fn default() -> Self {
        let mut window = [0.0_f32; consts::DRONE_WINDOW_FRAMES];
        let denom: f64 = consts::DRONE_WINDOW_FRAMES.as_();
        for (idx, tap) in window.iter_mut().enumerate() {
            let phase: f64 = idx.as_();
            *tap = (0.5 * (1.0 - (TAU * phase / denom).cos())).as_();
        }
        Self { window }
    }
}

impl DroneWindow {
    pub(crate) fn sample_frame(
        &self,
        tick: u64,
        backing: &SampleBacking,
        center: f64,
        channels: usize,
    ) -> [f32; consts::MAX_CHANNELS] {
        let mut out = [0.0_f32; consts::MAX_CHANNELS];
        let (win, half) = (consts::DRONE_WINDOW_FRAMES, consts::DRONE_WINDOW_FRAMES / 2);
        let win_u64: u64 = win.as_();
        let step = usize::try_from(tick % win_u64).unwrap_or(0);
        let step_b = (step + half) % win;
        let last: i64 = backing.frames().saturating_sub(1).as_();
        let (base, hi): (i64, i64) = (center.floor().as_(), half.as_());
        let h_a = tick / win_u64;
        let h_b = (tick.saturating_add(half.as_()) / win_u64).wrapping_add(consts::GRAIN_SALT);
        let at = |seed, offset: i64| -> usize {
            (base + grain_offset(seed, win) + offset - hi)
                .clamp(0, last)
                .as_()
        };
        let (idx_a, idx_b) = (at(h_a, step.as_()), at(h_b, step_b.as_()));
        let src_ch = usize::from(backing.spec().channels());
        for (ch, dst) in out.iter_mut().enumerate().take(channels) {
            let a = backing.resident_sample(ch % src_ch, idx_a).unwrap_or(0.0);
            let b = backing.resident_sample(ch % src_ch, idx_b).unwrap_or(0.0);
            *dst = a.mul_add(self.window[step], b * self.window[step_b]);
        }
        out
    }
}

fn grain_offset(seed: u64, win: usize) -> i64 {
    let mixed = seed
        .wrapping_mul(consts::GRAIN_MUL)
        .wrapping_add(consts::GRAIN_ADD);
    let span: u64 = (win / consts::GRAIN_DIV).max(1).as_();
    let rem: i64 = (mixed % (span.saturating_mul(consts::GRAIN_SIDES) + 1)).as_();
    let center: i64 = span.as_();
    rem - center
}
