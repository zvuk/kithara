mod art;
mod binding;
mod color;
mod doc;
mod hit;
mod interaction;
mod measure;
mod motion;
mod node;
mod node_access;
mod style;

pub use self::{
    art::{ArtRef, ArtState, Segment, SegmentHit, StateArt},
    binding::{BindingRef, HintSource, ViewSet},
    color::ColorSource,
    doc::{ChromeStyle, ModuleDoc, ModuleDrop, parse_module},
    hit::HitRegion,
    interaction::{DetentSpec, Interaction, StageSpec},
    measure::{Measure, MeasureAxis, RowSide},
    motion::{Easing, Motion, Pose, Repeat},
    node::{AdaptiveStep, ControlNode, CrossfaderSide, Include, Magnet, PressButton},
    style::{
        ButtonStyle, ChipStyle, Deck, DeckSummaryStyle, FaderStyle, GlyphStyle, IconName,
        KnobOrigin, KnobStyle, PopoverAlign, PopoverAt, PopoverDismiss, ScalarFormat, TabSide,
        TableColumn, TableColumnStyle, TableFrame, TextAlign, TextStyle, Tone, VuStereoStyle,
        VuVerticalStyle, WaveStyle, WindowControlsStyle,
    },
};
pub(crate) use self::{
    interaction::{Behavior, BoundPress, merge_interactions},
    style::text_roles,
};
