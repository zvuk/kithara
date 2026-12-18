mod curve;
mod deck;
mod rack;

pub(crate) use curve::{CurveCursor, ParameterCurve};
pub use curve::{ParameterCurveError, ParameterKnot};
pub use deck::{DeckParameter, DeckProgram, FxTarget, LayoutRevision};
pub use rack::{
    FxRackSnapshot, FxSlotAddress, FxSlotChange, FxSlotParamSnapshot, FxSlotRefusal, FxSlotSnapshot,
};
