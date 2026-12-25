use std::{
    fmt,
    num::NonZeroUsize,
    ops::{Deref, DerefMut, Range},
};

use kithara_dsp::{
    add, crossfade_linear,
    delay::{DelayError, DelayLine, Tap},
    filter::{self, StateVariableFilter, SvfDesign},
    last_loud, scale_in_place,
};

use super::CombError;
use crate::consts;

/// Feedback history with crossfades, one pending tap and measured ring-out.
/// The latest pending tap wins. Loop stability belongs to the caller.
/// All reads precede writes; processing never allocates.
pub(super) struct FeedbackComb<const CHANNELS: usize> {
    line: DelayLine,
    cross_frames: NonZeroUsize,
    cross: Option<Cross>,
    pending: Option<Tap>,
    filter: StateVariableFilter<CHANNELS>,
    design: SvfDesign,
    delay: Tap,
    scratch: [[f32; consts::COMB_CHUNK]; CHANNELS],
    gain: f32,
    quiet: usize,
    window: usize,
}

#[derive(Clone, Copy, Debug)]
struct Cross {
    from: Tap,
    done: usize,
}

impl<const CHANNELS: usize> FeedbackComb<CHANNELS> {
    pub(super) fn new(
        line: DelayLine,
        delay: Tap,
        cross: NonZeroUsize,
        design: SvfDesign,
        gain: f32,
    ) -> Self {
        let mut comb = Self {
            line,
            gain,
            delay,
            design,
            filter: StateVariableFilter::new(),
            cross: None,
            pending: None,
            cross_frames: cross,
            window: 0,
            quiet: usize::MAX,
            scratch: [[0.0; consts::COMB_CHUNK]; CHANNELS],
        };
        comb.retune(design);
        comb
    }

    fn advance(&mut self, frames: usize) {
        let Some(cross) = &mut self.cross else {
            return;
        };
        cross.done = cross.done.saturating_add(frames);
        if cross.done >= self.cross_frames.get() {
            self.cross = None;
            if let Some(delay) = self.pending.take() {
                self.retime(delay);
            }
        }
    }

    fn measure_quiet(previous: usize, written: &[&mut [f32]]) -> usize {
        let frames = written.first().map_or(0, |plane| plane.len());
        written
            .iter()
            .filter_map(|plane| last_loud(plane, consts::COMB_FLOOR))
            .max()
            .map_or_else(
                || previous.saturating_add(frames),
                |frame| frames.saturating_sub(frame).saturating_sub(1),
            )
    }

    /// Validates every plane before advancing history or filter state.
    pub(super) fn process<I, O>(
        &mut self,
        input: &[I],
        output: &mut [O],
        range: Range<usize>,
    ) -> Result<(), CombError>
    where
        I: Deref<Target = [f32]>,
        O: DerefMut<Target = [f32]>,
    {
        let covers = |plane: &[f32]| plane.get(range.clone()).is_some();
        if input.len() != CHANNELS
            || output.len() != CHANNELS
            || !input.iter().all(|plane| covers(plane))
            || !output.iter().all(|plane| covers(plane))
        {
            return Err(DelayError::Shape.into());
        }
        let mut start = range.start;
        while start < range.end {
            let end = start.saturating_add(self.span(range.end.saturating_sub(start)));
            self.render(input, output, start..end)?;
            self.advance(end.saturating_sub(start));
            start = end;
        }
        Ok(())
    }

    fn render<I, O>(
        &mut self,
        input: &[I],
        output: &mut [O],
        range: Range<usize>,
    ) -> Result<(), CombError>
    where
        I: Deref<Target = [f32]>,
        O: DerefMut<Target = [f32]>,
    {
        let Self {
            line,
            cross_frames,
            cross,
            filter,
            design,
            delay,
            gain,
            quiet,
            scratch,
            ..
        } = self;
        let frames = range.len();
        let mut sends = scratch
            .each_mut()
            .map(|send| send.get_mut(..frames).unwrap_or_default());
        for (channel, (plane, send)) in output.iter_mut().zip(&mut sends).enumerate() {
            let read = plane.get_mut(range.clone()).unwrap_or_default();
            line.read(channel, *delay, read)?;
            if let Some(cross) = *cross {
                line.read(channel, cross.from, send)?;
                crossfade_linear(
                    send,
                    read,
                    NonZeroUsize::MIN,
                    cross.done.saturating_add(1),
                    cross_frames.get(),
                );
            }
            send.copy_from_slice(read);
        }
        filter.process_fixed(&mut sends, 0..frames, design)?;
        if frames == 1 {
            for (send, plane) in sends.iter_mut().zip(input) {
                send[0] *= *gain;
                send[0] += plane[range.start];
            }
        } else {
            for (send, plane) in sends.iter_mut().zip(input) {
                scale_in_place(send, *gain);
                add(plane.get(range.clone()).unwrap_or_default(), send);
            }
        }
        line.write(&sends, 0..frames)?;
        *quiet = Self::measure_quiet(*quiet, &sends);
        Ok(())
    }

    /// Clears the history and moves to the last requested tap at once.
    pub(super) fn reset(&mut self) {
        self.line.reset();
        self.filter.reset();
        self.cross = None;
        self.delay = self.pending.take().unwrap_or(self.delay);
        self.quiet = usize::MAX;
    }

    pub(super) fn retime(&mut self, delay: Tap) {
        if self.cross.is_some() {
            self.pending = Some(delay);
        } else if delay != self.delay {
            self.cross = Some(Cross {
                from: self.delay,
                done: 0,
            });
            self.delay = delay;
        }
    }

    /// Replaces the prepared LP/HP design without changing filter history.
    pub(super) fn retune(&mut self, design: SvfDesign) {
        self.window = self
            .line
            .capacity()
            .get()
            .saturating_add(filter::decay_frames(design, f64::from(consts::COMB_FLOOR)));
        self.design = design;
    }

    /// Whether nothing above -120 dBFS has entered the history over the
    /// ring-out window and no tap crossfade is active or waiting.
    #[must_use]
    pub(super) const fn rung_out(&self) -> bool {
        self.quiet >= self.window && self.cross.is_none() && self.pending.is_none()
    }

    /// Ends a running cross already beyond its new length.
    pub(super) fn set_cross(&mut self, frames: NonZeroUsize) {
        self.cross_frames = frames;
        self.advance(0);
    }

    pub(super) const fn set_gain(&mut self, gain: f32) {
        self.gain = gain;
    }

    fn span(&self, rest: usize) -> usize {
        let span = rest.min(consts::COMB_CHUNK).min(self.delay.whole());
        self.cross.map_or(span, |cross| {
            span.min(cross.from.whole())
                .min(self.cross_frames.get().saturating_sub(cross.done))
        })
    }

    pub(super) fn tap(&self, frames: f64) -> Result<Tap, DelayError> {
        self.line.tap(frames)
    }
}

impl<const CHANNELS: usize> fmt::Debug for FeedbackComb<CHANNELS> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FeedbackComb")
            .field("line", &self.line)
            .field("gain", &self.gain)
            .field("delay", &self.delay)
            .field("cross", &self.cross)
            .field("pending", &self.pending)
            .field("cross_frames", &self.cross_frames)
            .field("window", &self.window)
            .field("quiet", &self.quiet)
            .finish_non_exhaustive()
    }
}
