mod art;
mod binding;
mod color;
mod doc;
mod hit;
mod measure;
mod motion;
mod node;
mod node_access;
mod node_parts;
mod style;

pub(crate) use self::style::text_roles;
pub use self::{
    art::{ArtRef, ArtState, Segment, SegmentHit, StateArt},
    binding::{BindingRef, HintSource, ViewSet},
    color::ColorSource,
    doc::{ChromeStyle, ModuleDoc, ModuleDrop, parse_module},
    hit::HitRegion,
    measure::{Measure, MeasureAxis, RowSide},
    motion::{Easing, LayerClip, Motion, Pose, Repeat},
    node::ControlNode,
    node_parts::{
        AdaptiveStep, ContextMenu, CrossfaderSide, Include, Magnet, PressButton, ScrollSection,
    },
    style::{
        ButtonStyle, ChipStyle, Deck, DeckSummaryStyle, DualRingSelector, FaderStyle, GlyphStyle,
        IconName, KnobOrigin, KnobStyle, PopoverAlign, PopoverAt, PopoverDismiss, ScalarFormat,
        TabSide, TableColumn, TableColumnStyle, TableFrame, TextAlign, TextStyle, Tone,
        VuStereoStyle, VuVerticalStyle, WaveStyle, WindowControlsStyle,
    },
};
pub(crate) use super::interaction::{Behavior, BoundPress};
pub use super::interaction::{DetentSpec, Interaction, StageSpec};
