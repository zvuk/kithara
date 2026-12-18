use kithara_command::Seq;
use kithara_signal::SessionFrame;

use crate::bridge::{CurveCursor, ParameterCurve};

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
}

impl ParameterState {
    pub(in crate::rt) fn begin(&mut self, seq: Seq) {
        self.program = ProgramState::Pending(seq);
        self.cursor = CurveCursor::default();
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
            self.program = ProgramState::Running(seq);
        }
    }
}
