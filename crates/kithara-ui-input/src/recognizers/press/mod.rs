mod double_click;
mod lifecycle;

pub use double_click::DoubleClick;
pub use lifecycle::{
    PressError, PressEvent, PressKind, PressPolicy, PressState, RepeatPolicy, RepeatStage,
};
