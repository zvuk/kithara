use std::{num::NonZeroU32, ops::Range};

use kithara_dsp::fade::{self, FadeCurve};
use kithara_signal::SessionFrame;
use kithara_sync::SessionAnchor;
use kithara_warp::RenderContext;
use num_traits::{AsPrimitive, ToPrimitive, cast};

use crate::{
    CrossfadeEnvelope, CrossfadeLength, CrossfadeSettings, consts::FADE_CHUNK,
    envelope::beat_endpoint,
};

#[derive(Clone, Copy, Debug)]
enum Direction {
    In,
    Out,
    DeclickOut,
    MaterialOut,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct TrackFade {
    envelope: CrossfadeEnvelope,
    direction: Direction,
    #[field(get, copy)]
    settled: bool,
    frame: u64,
    frames: u64,
    /// Gain the current fade started from.
    from: f32,
    /// Gain at the last session frame.
    gain: f32,
    clock: Option<(SessionAnchor, SessionFrame, SessionFrame)>,
}

/// A fade that holds its track silent until `fade_in` or `play` starts it.
impl Default for TrackFade {
    fn default() -> Self {
        Self {
            envelope: CrossfadeEnvelope::physical(CrossfadeSettings::default()),
            direction: Direction::Out,
            settled: true,
            frame: 1,
            frames: 0,
            from: 0.0,
            gain: 0.0,
            clock: None,
        }
    }
}

impl TrackFade {
    pub(super) fn fade_in(&mut self, envelope: CrossfadeEnvelope, sample_rate: NonZeroU32) {
        self.start(Direction::In, envelope, sample_rate);
    }

    pub(super) fn fade_out(&mut self, envelope: CrossfadeEnvelope, sample_rate: NonZeroU32) {
        self.start(Direction::Out, envelope, sample_rate);
    }

    pub(super) fn declick_out(&mut self, settings: CrossfadeSettings, sample_rate: NonZeroU32) {
        self.start(
            Direction::DeclickOut,
            CrossfadeEnvelope::physical(settings),
            sample_rate,
        );
    }

    pub(super) fn material_out(&mut self, settings: CrossfadeSettings, sample_rate: NonZeroU32) {
        self.start(
            Direction::MaterialOut,
            CrossfadeEnvelope::physical(settings),
            sample_rate,
        );
    }

    pub(super) const fn is_material_cut(&self) -> bool {
        matches!(self.direction, Direction::MaterialOut)
    }

    fn frames(duration: CrossfadeLength, sample_rate: NonZeroU32) -> u64 {
        let CrossfadeLength::Seconds(duration) = duration else {
            return u64::MAX;
        };
        let sample_rate = cast::<u32, f32>(sample_rate.get()).unwrap_or(f32::MAX);
        (duration * sample_rate)
            .round()
            .to_u64()
            .unwrap_or(u64::MAX)
    }

    pub(super) fn prepare(&mut self, context: &RenderContext<'_>, at: SessionFrame) {
        if self.settled {
            return;
        }
        let Some(anchor) = context.anchor_at(at) else {
            return;
        };
        let Some((_, beat)) = self.envelope.beats() else {
            return;
        };
        let end = match self.clock {
            None if self.frame == 0 => {
                let Some((rebased, end)) = self.envelope.rebase_at(anchor, at) else {
                    return;
                };
                self.envelope = rebased;
                Some(end)
            }
            Some((previous, _, end)) if previous == anchor => Some(end),
            _ => beat_endpoint(anchor, beat),
        };
        if let Some(end) = end {
            self.clock = Some((anchor, at, end));
            self.frames = self.frame.saturating_add(end.frames_since(at).unwrap_or(0));
        }
    }

    pub(super) fn mix_range(
        &self,
        scratch_bufs: &mut [&mut [f32]],
        mix_bufs: &mut [&mut [f32]],
        range: Range<usize>,
    ) {
        const MIN_STEREO_CHANNELS: usize = 2;
        if scratch_bufs.len() < MIN_STEREO_CHANNELS || mix_bufs.len() < MIN_STEREO_CHANNELS {
            return;
        }
        let (output_l_slice, output_r_slice) = mix_bufs.split_at_mut(1);
        let output_l = &mut output_l_slice[0][range.clone()];
        let output_r = &mut output_r_slice[0][range.clone()];
        let input_l = &scratch_bufs[0][range.clone()];
        let input_r = &scratch_bufs[1][range];
        let last = if self.envelope.beats().is_some() {
            self.frames
        } else {
            self.frames.saturating_sub(1)
        };
        let fading = usize::try_from(last.saturating_sub(self.frame))
            .unwrap_or(usize::MAX)
            .min(output_l.len());
        let (output_l, settled_l) = output_l.split_at_mut(fading);
        let (output_r, settled_r) = output_r.split_at_mut(fading);
        let (input_l, unity_l) = input_l.split_at(fading);
        let (input_r, unity_r) = input_r.split_at(fading);
        if !settled_l.is_empty() && self.directed_gain(1.0) == 1.0 {
            kithara_dsp::add(unity_l, settled_l);
            kithara_dsp::add(unity_r, settled_r);
        }
        for (index, ((out_l, out_r), (in_l, in_r))) in output_l
            .chunks_mut(FADE_CHUNK)
            .zip(output_r.chunks_mut(FADE_CHUNK))
            .zip(input_l.chunks(FADE_CHUNK).zip(input_r.chunks(FADE_CHUNK)))
            .enumerate()
        {
            let offset = u64::try_from(index.saturating_mul(FADE_CHUNK)).unwrap_or(u64::MAX);
            let mut gain = [0.0; FADE_CHUNK];
            let gain = &mut gain[..out_l.len()];
            self.fading_gains(self.frame.saturating_add(offset), gain);
            kithara_dsp::mul_add(in_l, gain, out_l);
            kithara_dsp::mul_add(in_r, gain, out_r);
        }
    }

    /// The gains of the frames from `first`, all before the fade's last
    /// frame: `gain_at`'s operations in the same order.
    fn fading_gains(&self, first: u64, gain: &mut [f32]) {
        if self.envelope.beats().is_some() {
            let mut frame = first;
            for value in gain.iter_mut() {
                *value = self.gain_at(frame);
                frame = frame.saturating_add(1);
            }
            return;
        }
        match self.direction {
            Direction::In => {
                self.crossfade(first, gain);
                kithara_dsp::affine(gain, 1.0 - self.from, self.from);
            }
            Direction::Out => {
                self.crossfade(first, gain);
                kithara_dsp::affine(gain, self.from, 0.0);
            }
            Direction::DeclickOut | Direction::MaterialOut => {
                let frames = cast::<u64, f32>(self.frames).unwrap_or(f32::MAX);
                Self::frame_indices(first.saturating_add(1), gain);
                kithara_dsp::div(gain, frames);
                kithara_dsp::affine(gain, -1.0, 1.0);
                kithara_dsp::affine(gain, self.from, 0.0);
            }
        }
    }

    /// Side of `CrossfadeSettings::gains` used for frames from `first`.
    /// Uses incoming gain fading in and outgoing gain fading out.
    fn crossfade(&self, first: u64, gain: &mut [f32]) {
        let settings = self.envelope.settings();
        let frames = gain.len();
        self.positions(first, gain);
        let mut outgoing = [0.0; FADE_CHUNK];
        let mut incoming = [0.0; FADE_CHUNK];
        fade::gains(
            FadeCurve::from(settings.curve),
            gain,
            &mut outgoing[..frames],
            &mut incoming[..frames],
        );
        let selected = if matches!(self.direction, Direction::In) {
            &incoming[..frames]
        } else {
            &outgoing[..frames]
        };
        for (position, &selected) in gain.iter_mut().zip(selected.iter()) {
            let (out, into) = FadeCurve::Linear.compute_gains_0_to_1(*position);
            let linear = if matches!(self.direction, Direction::In) {
                into
            } else {
                out
            };
            *position = settings.depth.mul_add(selected - linear, linear);
        }
    }

    /// Curve position `u` for frames from `first`, mapped through the pivot.
    /// Uses `CrossfadeSettings::gains` IEEE order so every `u` is bit-identical.
    fn positions(&self, first: u64, u: &mut [f32]) {
        let last = cast::<u64, f32>(self.frames.saturating_sub(1)).unwrap_or(f32::MAX);
        let position = self.envelope.settings().position;
        Self::frame_indices(first, u);
        kithara_dsp::div(u, last);
        let (rising, falling) = u.split_at_mut(u.partition_point(|&x| x <= position));
        kithara_dsp::div(rising, 2.0 * position);
        kithara_dsp::affine(falling, 1.0, -position);
        kithara_dsp::div(falling, 2.0 * (1.0 - position));
        kithara_dsp::affine(falling, 1.0, 0.5);
    }

    /// Advance in integers so rounding above 2^24 does not depend on block boundaries.
    fn frame_indices(mut frame: u64, output: &mut [f32]) {
        for value in output {
            *value = cast::<u64, f32>(frame).unwrap_or(f32::MAX);
            frame = frame.saturating_add(1);
        }
    }

    pub(super) fn advance(&mut self, frames: usize) {
        if frames == 0 {
            return;
        }
        let frames = u64::try_from(frames).unwrap_or(u64::MAX);
        self.gain = self.gain_at(self.frame.saturating_add(frames - 1));
        self.frame = self.frame.saturating_add(frames);
        self.settled = self.frame >= self.frames;
        if let Some((_, at, _)) = &mut self.clock {
            *at = SessionFrame::new(
                i64::from(*at).saturating_add(i64::try_from(frames).unwrap_or(i64::MAX)),
            );
        }
        if self.settled && self.envelope.beats().is_some() {
            self.gain = self.directed_gain(1.0);
        }
    }

    fn gain_at(&self, frame: u64) -> f32 {
        let progress = if let (Some((start, end)), Some((anchor, at, _))) =
            (self.envelope.beats(), self.clock)
        {
            let offset = i64::try_from(frame.saturating_sub(self.frame)).unwrap_or(i64::MAX);
            let frame = SessionFrame::new(i64::from(at).saturating_add(offset));
            anchor.beat_at(frame).map_or(0.0, |beat| {
                ((f64::from(beat) - f64::from(start)) / (f64::from(end) - f64::from(start)))
                    .clamp(0.0, 1.0)
                    .as_()
            })
        } else if self.frames <= 1 {
            1.0
        } else if matches!(
            self.direction,
            Direction::DeclickOut | Direction::MaterialOut
        ) {
            let frame = cast::<u64, f32>(frame.saturating_add(1)).unwrap_or(f32::MAX);
            let frames = cast::<u64, f32>(self.frames).unwrap_or(f32::MAX);
            (frame / frames).min(1.0)
        } else {
            let frame = cast::<u64, f32>(frame).unwrap_or(f32::MAX);
            let frames = cast::<u64, f32>(self.frames - 1).unwrap_or(f32::MAX);
            (frame / frames).min(1.0)
        };
        self.directed_gain(progress)
    }

    fn directed_gain(&self, progress: f32) -> f32 {
        let (out, into) = self.envelope.settings().gains(progress);
        match self.direction {
            Direction::In => (1.0 - self.from).mul_add(into, self.from),
            Direction::Out => self.from * out,
            Direction::DeclickOut | Direction::MaterialOut => self.from * (1.0 - progress),
        }
    }

    pub(super) fn play(&mut self, _sample_rate: NonZeroU32) {
        self.direction = Direction::In;
        self.frame = 1;
        self.frames = 0;
        self.settled = true;
        self.from = 1.0;
        self.gain = 1.0;
        self.envelope = CrossfadeEnvelope::physical(self.envelope.settings());
        self.clock = None;
    }

    /// Starts a fade from the current session gain, so a fade that
    /// reverses another one continues from where it was instead of stepping.
    fn start(
        &mut self,
        direction: Direction,
        envelope: CrossfadeEnvelope,
        sample_rate: NonZeroU32,
    ) {
        self.envelope = envelope;
        self.clock = None;
        self.direction = direction;
        self.from = self.gain;
        self.frame = 0;
        self.frames = Self::frames(envelope.settings().duration, sample_rate);
        self.settled = self.frames == 0 && matches!(direction, Direction::In);
    }

    delegate::delegate! {
        to self {
            #[expr(self.gain)]
            /// Gain at the last session frame.
            pub(super) const fn gain(&self) -> f32;
        }
    }

    /// Whether the envelope is on its way down to silence.
    pub(super) const fn is_fading_out(&self) -> bool {
        matches!(
            self.direction,
            Direction::Out | Direction::DeclickOut | Direction::MaterialOut
        ) && !self.settled
    }

    /// Frames until the envelope settles.
    pub(super) const fn remaining(&self) -> u64 {
        self.frames.saturating_sub(self.frame)
    }

    pub(super) fn end(&self, at: SessionFrame) -> Option<crate::FadeEnd> {
        if !self.is_fading_out() {
            return None;
        }
        if let Some((_, end)) = self.envelope.beats() {
            return Some(crate::FadeEnd::Beat(end));
        }
        let remaining = i64::try_from(self.remaining()).ok()?;
        i64::from(at)
            .checked_add(remaining)
            .map(|end| crate::FadeEnd::Frame(SessionFrame::new(end)))
    }

    pub(super) fn stop(&mut self) {
        self.direction = Direction::Out;
        self.frame = 1;
        self.frames = 0;
        self.settled = true;
        self.from = 0.0;
        self.gain = 0.0;
        self.envelope = CrossfadeEnvelope::physical(self.envelope.settings());
        self.clock = None;
    }

    pub(super) fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        if self.envelope.beats().is_some() {
            return;
        }
        let endpoint = match self.direction {
            Direction::DeclickOut | Direction::MaterialOut => 0,
            Direction::In | Direction::Out => 1,
        };
        let steps = self.frames.saturating_sub(endpoint);
        let progress = if steps == 0 {
            1.0
        } else {
            let frame = cast::<u64, f64>(self.frame).unwrap_or(f64::MAX);
            let steps = cast::<u64, f64>(steps).unwrap_or(f64::MAX);
            frame / steps
        };
        self.frames = Self::frames(self.envelope.settings().duration, sample_rate);
        let steps = self.frames.saturating_sub(endpoint);
        self.frame = if steps == 0 {
            self.frames
        } else {
            let steps = cast::<u64, f64>(steps).unwrap_or(f64::MAX);
            (progress * steps).round().to_u64().unwrap_or(u64::MAX)
        };
    }
}
