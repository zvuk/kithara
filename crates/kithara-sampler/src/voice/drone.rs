use std::f64::consts::PI;

use num_traits::AsPrimitive;

use crate::{SampleBacking, VoiceId, consts};

pub(crate) struct DronePool {
    slots: Vec<DroneSlot>,
    window: [f32; consts::DRONE_WINDOW_FRAMES],
}

struct DroneSlot {
    owner: Option<VoiceId>,
    frame: u64,
}

impl DronePool {
    pub(crate) fn new(capacity: usize) -> Self {
        let mut window = [0.0_f32; consts::DRONE_WINDOW_FRAMES];
        let denom: f64 = consts::DRONE_WINDOW_FRAMES.as_();
        for (idx, tap) in window.iter_mut().enumerate() {
            let phase: f64 = idx.as_();
            *tap = (0.5 * (1.0 - (2.0 * PI * phase / denom).cos())).as_();
        }
        Self {
            slots: (0..capacity)
                .map(|_| DroneSlot {
                    owner: None,
                    frame: 0,
                })
                .collect(),
            window,
        }
    }

    pub(crate) fn bind(&mut self, index: usize, id: VoiceId) {
        if let Some(slot) = self.slots.get_mut(index)
            && slot.owner != Some(id)
        {
            slot.owner = Some(id);
            slot.frame = 0;
        }
    }

    pub(crate) fn release(&mut self, index: usize, id: VoiceId) {
        if let Some(slot) = self.slots.get_mut(index)
            && slot.owner == Some(id)
        {
            slot.owner = None;
            slot.frame = 0;
        }
    }

    pub(crate) fn sample_frame(
        &mut self,
        index: usize,
        backing: &SampleBacking,
        center: f64,
        channels: usize,
    ) -> [f32; consts::MAX_CHANNELS] {
        let mut out = [0.0_f32; consts::MAX_CHANNELS];
        let Some(slot) = self.slots.get_mut(index) else {
            return out;
        };
        let (win, half) = (consts::DRONE_WINDOW_FRAMES, consts::DRONE_WINDOW_FRAMES / 2);
        let win_u64: u64 = win.as_();
        let step = usize::try_from(slot.frame % win_u64).unwrap_or(0);
        let step_b = (step + half) % win;
        let total = backing.frames().max(1);
        let (base, hi): (i64, i64) = (center.floor().as_(), half.as_());
        let h_a = slot.frame / win_u64;
        let h_b =
            (slot.frame.saturating_add(half.as_()) / win_u64).wrapping_add(consts::GRAIN_SALT);
        let idx_a = clamp_frame(base + grain_offset(h_a, win) + step.as_() - hi, total);
        let idx_b = clamp_frame(base + grain_offset(h_b, win) + step_b.as_() - hi, total);
        let src_ch = backing.channels().max(1);
        for (ch, dst) in out.iter_mut().enumerate().take(channels) {
            let a = backing.resident_sample(ch % src_ch, idx_a).unwrap_or(0.0);
            let b = backing.resident_sample(ch % src_ch, idx_b).unwrap_or(0.0);
            *dst = a.mul_add(self.window[step], b * self.window[step_b]);
        }
        slot.frame = slot.frame.saturating_add(1);
        out
    }
}

fn grain_offset(seed: u64, win: usize) -> i64 {
    let mixed = seed
        .wrapping_mul(consts::GRAIN_MUL)
        .wrapping_add(consts::GRAIN_ADD);
    let span: u64 = (win / consts::GRAIN_DIV).max(1).as_();
    let rem: i64 = (mixed % (span.saturating_mul(consts::GRAIN_SIDES) + 1)).as_();
    rem - span.as_()
}

fn clamp_frame(index: i64, total: usize) -> usize {
    index
        .clamp(0, i64::try_from(total.saturating_sub(1)).unwrap_or(0))
        .as_()
}
