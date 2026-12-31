use kithara_command::{ScopeId, Seq};
use kithara_effects::GainDb;
use kithara_signal::SessionFrame;

use super::{ParameterCurve, ParameterCurveError, ParameterKnot, ProgramVerdict};

/// Identity of the layout that gives an EQ band address its meaning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayoutRevision {
    scope: ScopeId,
    instance: Option<Seq>,
}

impl LayoutRevision {
    pub(crate) const fn new(scope: ScopeId, instance: Option<Seq>) -> Self {
        Self { scope, instance }
    }

    /// Address a layout already sent to this scope before its first rendered frame.
    #[must_use]
    pub const fn after(self, seq: Seq) -> Self {
        Self::new(self.scope, Some(seq))
    }

    #[must_use]
    pub fn instance(&self) -> Option<Seq> {
        self.instance
    }

    #[must_use]
    pub fn scope(&self) -> ScopeId {
        self.scope
    }
}

/// What an FX program moves in its unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FxTarget {
    /// The unit's route, in its `-1.0..=1.0` control domain.
    Route,
    /// A continuous parameter the held effect declares, by its index.
    Param(usize),
}

/// A continuous channel control, one band in its observed EQ layout, or a
/// target of one FX unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeckParameter {
    Trim,
    Volume,
    Crossfader,
    Filter,
    EqBand { band: usize, layout: LayoutRevision },
    Fx { unit: usize, target: FxTarget },
}

impl DeckParameter {
    pub(crate) const CHANNELS: usize = 3;
    pub(crate) const CROSSFADER: usize = 2;
    pub(crate) const EQ_START: usize = Self::FILTER + 1;
    pub(crate) const FILTER: usize = Self::CHANNELS;
    pub(crate) const TRIM: usize = 0;
    pub(crate) const VOLUME: usize = 1;

    pub(crate) const fn eq_index(band: usize) -> usize {
        Self::EQ_START.saturating_add(band)
    }

    pub(crate) const fn fixed(self) -> Option<usize> {
        match self {
            Self::Trim => Some(Self::TRIM),
            Self::Volume => Some(Self::VOLUME),
            Self::Crossfader => Some(Self::CROSSFADER),
            Self::Filter => Some(Self::FILTER),
            Self::EqBand { .. } | Self::Fx { .. } => None,
        }
    }
}

/// Prepared native-unit values for one deck parameter on session frames.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct DeckProgram {
    parameter: DeckParameter,
    #[field(#[must_use] get, vis = "pub(crate)")]
    curve: ParameterCurve,
}

impl DeckProgram {
    pub const MAX_KNOTS: usize = ParameterCurve::MAX_KNOTS;

    /// Checks ordered knots and native control range off the audio thread.
    /// The deck checks effect parameter ranges against its active effect descriptor.
    /// # Errors
    /// Refuses malformed knots and nonfinite or out-of-range values.
    pub fn new(
        parameter: DeckParameter,
        knots: Vec<ParameterKnot>,
    ) -> Result<Self, ParameterCurveError> {
        let curve = ParameterCurve::new(knots)?;
        let range = curve.value_range();
        let domain = match parameter {
            DeckParameter::Filter
            | DeckParameter::Fx {
                target: FxTarget::Route,
                ..
            } => -1.0..=1.0,
            DeckParameter::EqBand { .. } => {
                f64::from(f32::from(GainDb::MIN))..=f64::from(f32::from(GainDb::MAX))
            }
            DeckParameter::Fx {
                target: FxTarget::Param(_),
                ..
            } => f64::MIN..=f64::MAX,
            _ => 0.0..=1.0,
        };
        if !domain.contains(range.start()) || !domain.contains(range.end()) {
            return Err(ParameterCurveError::Range);
        }
        Ok(Self { parameter, curve })
    }

    #[must_use]
    pub fn parameter(&self) -> DeckParameter {
        self.parameter
    }

    pub(crate) fn set_verdict(&mut self, verdict: ProgramVerdict) {
        self.curve.verdict = verdict;
    }

    delegate::delegate! {
        to self.curve {
            /// First addressed session frame.
            #[must_use]
            pub fn start(&self) -> SessionFrame;
            /// Last knot, whose value is held afterward.
            #[must_use]
            pub fn end(&self) -> SessionFrame;
            /// Read this verdict only on an applied receipt.
            #[must_use]
            #[field]
            pub fn verdict(&self) -> ProgramVerdict;
        }
    }
}
