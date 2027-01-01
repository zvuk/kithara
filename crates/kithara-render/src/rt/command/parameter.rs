use std::num::NonZeroU32;

use kithara_command::Seq;
use kithara_dsp::param::{SmoothedParam64, SmootherConfig};
use kithara_signal::SessionFrame;

use crate::bridge::{CurveCursor, CurveShape, ParameterCurve};

#[derive(Clone, Copy, Default)]
pub(in crate::rt) enum ProgramState {
    #[default]
    Manual,
    Pending(Seq),
    Running(Seq),
    Held(Seq),
}

impl ProgramState {
    pub(in crate::rt) fn active(self) -> Option<Seq> {
        match self {
            Self::Pending(seq) | Self::Running(seq) => Some(seq),
            Self::Manual | Self::Held(_) => None,
        }
    }

    pub(in crate::rt) fn applied(self) -> Option<Seq> {
        match self {
            Self::Running(seq) | Self::Held(seq) => Some(seq),
            Self::Manual | Self::Pending(_) => None,
        }
    }

    pub(in crate::rt) const fn is_manual(self) -> bool {
        matches!(self, Self::Manual)
    }
}

#[derive(Clone, Copy, Default)]
pub(in crate::rt) struct ParameterState {
    pub(in crate::rt) authority: Option<Seq>,
    pub(in crate::rt) program: ProgramState,
    /// Whether the parameter progresses in the logarithm of its value.
    pub(in crate::rt) logarithmic: bool,
    pub(in crate::rt) seen_revision: u64,
    cursor: CurveCursor,
    pub(in crate::rt) origin: Option<(SessionFrame, f64)>,
    pub(in crate::rt) manual: Option<ManualGlide>,
}

impl ParameterState {
    pub(in crate::rt) fn begin(&mut self, seq: Seq) {
        self.manual = None;
        self.program = ProgramState::Pending(seq);
        self.cursor = CurveCursor::default();
    }

    pub(in crate::rt) fn takeover_value(
        &mut self,
        curve: &ParameterCurve,
        at: SessionFrame,
        current: f64,
    ) -> f64 {
        if let Some((frame, origin)) = self.origin
            && frame == at
        {
            return origin;
        }
        let mut sample = [current];
        self.write(curve, at, &mut sample);
        sample[0]
    }

    pub(in crate::rt) fn write(
        &mut self,
        curve: &ParameterCurve,
        at: SessionFrame,
        values: &mut [f64],
    ) {
        if values.is_empty() {
            return;
        }
        curve.write(&mut self.cursor, at, values, self.logarithmic);
        if let Some(seq) = self.program.active() {
            if SessionFrame::new(
                i64::from(at).saturating_add(
                    i64::try_from(values.len().saturating_sub(1)).unwrap_or(i64::MAX),
                ),
            ) < curve.start()
            {
                return;
            }
            self.origin = None;
            self.program = ProgramState::Running(seq);
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::rt) struct ManualGlide {
    pub(in crate::rt) smoother: SmoothedParam64,
    endpoints: Option<[f64; 2]>,
}

impl ManualGlide {
    pub(in crate::rt) fn native(from: f64, to: f64, rate: NonZeroU32) -> Self {
        let mut smoother =
            SmoothedParam64::new(from, (to - from).abs(), SmootherConfig::default(), rate);
        smoother.set_value(to);
        Self {
            smoother,
            endpoints: None,
        }
    }

    pub(in crate::rt) fn current_value(&self) -> f64 {
        let mut sample = [self.smoother.current_value()];
        if let Some(endpoints) = self.endpoints {
            CurveShape::LINEAR.process(&mut sample, endpoints);
        }
        sample[0]
    }

    pub(in crate::rt) fn effect(from: f64, to: f64, rate: NonZeroU32) -> Self {
        Self {
            endpoints: Some([from, to]),
            ..Self::native(0.0, 1.0, rate)
        }
    }

    pub(in crate::rt) fn step(&mut self) -> bool {
        if self.smoother.has_settled() {
            return true;
        }
        self.smoother.next_smoothed();
        self.smoother.settle()
    }

    pub(in crate::rt) fn write(&mut self, values: &mut [f64]) {
        for value in &mut *values {
            self.step();
            *value = self.smoother.current_value();
        }
        if let Some(endpoints) = self.endpoints {
            CurveShape::LINEAR.process(values, endpoints);
        }
    }
}
