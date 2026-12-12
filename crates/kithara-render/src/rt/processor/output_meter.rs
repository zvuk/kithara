use std::num::NonZeroU32;

use kithara_command::Seq;
use kithara_signal::{FrameCount, SessionFrame};

use crate::bridge::OutputMeterReport;

#[derive(Default)]
pub(in crate::rt) struct OutputMeter {
    command: Option<(Seq, bool)>,
    started_at: Option<SessionFrame>,
    sequence: u64,
    frames: usize,
    peaks: [f32; 2],
    pub(super) report: Option<OutputMeterReport>,
}

impl OutputMeter {
    pub(super) fn measure(
        &mut self,
        start: SessionFrame,
        left: &[f32],
        right: &[f32],
        rate: NonZeroU32,
    ) {
        let Some((activation, true)) = self.command else {
            return;
        };
        let at = self.started_at.take().unwrap_or(start);
        let skipped = at.frames_since(start).unwrap_or_default();
        let mut offset = usize::try_from(skipped)
            .unwrap_or(usize::MAX)
            .min(left.len());
        let window = FrameCount::for_seconds(1.0 / 30.0, rate).get().max(1);
        while offset < left.len() {
            let count = (window - self.frames).min(left.len() - offset);
            let end = offset + count;
            for (peak, channel) in self.peaks.iter_mut().zip([left, right]) {
                *peak = channel[offset..end]
                    .iter()
                    .fold(*peak, |peak, &sample| peak.max(finite_abs(sample)));
            }
            offset = end;
            self.frames += count;
            if self.frames == window {
                self.sequence = self.sequence.saturating_add(1);
                self.report = Some(OutputMeterReport {
                    activation,
                    sequence: self.sequence,
                    peaks: self.peaks,
                });
                self.frames = 0;
                self.peaks = [0.0; 2];
            }
        }
    }

    pub(in crate::rt) fn reset(&mut self) {
        self.started_at = None;
        self.frames = 0;
        self.peaks = [0.0; 2];
        self.report = None;
    }

    pub(in crate::rt) fn set_enabled(&mut self, enabled: bool, seq: Seq, at: SessionFrame) {
        if self.command.is_some_and(|(previous, _)| previous > seq) {
            return;
        }
        self.reset();
        self.command = Some((seq, enabled));
        self.started_at = enabled.then_some(at);
    }
}

/// Non-finite samples contribute nothing; a select keeps the reduction vectorized.
fn finite_abs(sample: f32) -> f32 {
    let magnitude = sample.abs();
    if magnitude < f32::INFINITY {
        magnitude
    } else {
        0.0
    }
}
