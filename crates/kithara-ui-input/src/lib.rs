mod cursor;
#[cfg(feature = "iced")]
pub mod iced;
mod input;
mod letters;
#[cfg(feature = "masonry")]
pub mod masonry;
mod modifiers;
mod outcome;
mod pointer;
pub mod recognizers;
mod text_input;

pub use cursor::{CursorShape, Hover};
pub(crate) use input::unhandled_input;
pub use input::{Hit, Input, InputMethod, Key, Scroll, ScrollAxis};
pub use modifiers::Modifiers;
pub use outcome::{Outcome, PointerOwnership, Propagation};
pub use pointer::{
    LeadPointer, MOUSE, PointerButton, PointerId, PointerInput, PointerPhase, mouse,
};
pub use recognizers::{
    Curve, CurveError, CurvedScalar, Detent, Direction, PressError, PressEvent, PressKind,
    PressPolicy, PressState, Projection, RepeatPolicy, RepeatStage,
};
pub use text_input::{InputMethodRequest, PreeditRef, TextInputLayout};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
