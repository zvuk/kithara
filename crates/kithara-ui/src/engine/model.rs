use std::ops::Range;

use num_traits::cast::AsPrimitive;

pub(crate) use crate::render::document::Presses;
use crate::{
    atoms::{
        knob::reported,
        route::{Disc, amount_of},
    },
    interact::{
        CursorShape, Hit, Hover, Outcome, ScrollAxis, TextInputLayout,
        recognizers::{DragEvent, Scalar, Track, WheelStep},
    },
    module::DualRingSelector,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScrollConfig {
    items: Option<ScrollItems>,
    axis: ScrollAxis,
    content_extent: f32,
    lane: f32,
}

impl ScrollConfig {
    pub(crate) const fn axis(self) -> ScrollAxis {
        self.axis
    }

    pub(crate) const fn content_extent(self) -> f32 {
        self.content_extent
    }

    pub(super) const fn item_layout(self) -> Option<ScrollItems> {
        self.items
    }

    pub(crate) const fn items(
        axis: ScrollAxis,
        content_extent: f32,
        count: usize,
        extent: f32,
        size: f32,
        cross_inset: f32,
    ) -> Self {
        Self {
            axis,
            content_extent,
            lane: cross_inset,
            items: Some(ScrollItems {
                cross_inset,
                extent,
                size,
                count,
            }),
        }
    }

    /// The strip along the list's far edge where the scroll thumb lives.
    pub(crate) const fn lane(self) -> f32 {
        self.lane
    }

    pub(crate) const fn plain(axis: ScrollAxis, content_extent: f32) -> Self {
        Self {
            axis,
            content_extent,
            lane: 0.0,
            items: None,
        }
    }

    pub(crate) fn with_lane(self, lane: f32) -> Self {
        Self { lane, ..self }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ScrollItems {
    pub(super) cross_inset: f32,
    pub(super) extent: f32,
    pub(super) size: f32,
    pub(super) count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Activation,
    Crossing,
    Segmented,
    Picker,
    TextInput,
    Scroll,
    Item,
    ColumnDivider,
    Fader,
    Crossfader,
    Knob,
    Route,
    StereoMeter,
    VerticalVu,
    Wave,
    HeroWave,
}

/// What a pressed activation publishes.
pub(crate) enum Press {
    /// The control's own activation, and the presses it declares besides.
    Activate(Presses),
    /// The text of the item pressed, by index; an item without one ignores the
    /// press.
    Texts(Vec<Option<String>>),
    /// This item of the control at `owner`. The keys press it too.
    Select { owner: String, index: usize },
}

/// The bindings that identify a dial across document rebuilds.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct KnobOwner {
    pub(crate) amount: String,
    pub(crate) mode: Option<String>,
    pub(crate) write: Option<String>,
    pub(crate) write_mode: Option<String>,
}

pub(crate) enum Descriptor {
    Activation {
        path: String,
        press: Press,
        policy: Option<crate::module::BoundPress>,
    },
    Crossing {
        path: String,
    },
    Segmented {
        path: String,
        item_count: usize,
    },
    Picker {
        path: String,
        item_count: usize,
        selected: Option<usize>,
    },
    TextInput {
        path: String,
        query: String,
        layout: TextInputLayout,
    },
    Scroll {
        path: String,
        config: ScrollConfig,
    },
    Item {
        target: String,
        path: String,
        count: usize,
    },
    ColumnDivider {
        path: String,
        scalar: Scalar,
        current: f32,
    },
    Fader {
        path: String,
        scalar: Scalar,
        drag_step: Option<f64>,
    },
    Crossfader {
        path: String,
    },
    Knob {
        path: String,
        knob: KnobInput,
        owner: Option<KnobOwner>,
    },
    Route {
        path: String,
        route: RouteInput,
        owner: Option<KnobOwner>,
    },
    StereoMeter {
        path: String,
    },
    VerticalVu {
        path: String,
    },
    Wave {
        path: String,
    },
    HeroWave {
        path: String,
        scale: f32,
        progress: f32,
        visible: Range<f32>,
        wheel_positive: f32,
        wheel_non_positive: f32,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct KnobInput {
    pub(crate) current: f32,
    pub(crate) travel: Travel,
    /// One arrow key.
    pub(crate) key_step: f32,
    /// One wheel tick.
    pub(crate) wheel_step: f32,
    /// Whether a reset is a command to the owner of the value.
    pub(crate) owner_resets: bool,
    pub(crate) owned: Option<OwnedInput>,
}

/// How far a hand moves a value.
#[derive(Clone, Copy)]
pub(crate) enum Travel {
    /// Up, this far from end to end, and this share of it while Shift is held.
    Up { range: f32, fine: f32 },
    /// To the point of the bar under the hand.
    Across,
}

/// What a control adds that gives back the value of a cancelled gesture.
#[derive(Clone, Copy)]
pub(crate) struct OwnedInput {
    /// The reach of the detent of a dial of two directions, whose value runs
    /// from -1 to 1. Any other value runs from 0 to 1.
    pub(crate) detent: Option<f32>,
    /// Whether a press is a command of its own.
    pub(crate) presses: bool,
    /// The value as the owner reports it.
    pub(crate) value: f64,
}

impl OwnedInput {
    /// The share of the travel at this value, unless it is outside the domain.
    fn travel(self, value: f64) -> Option<f32> {
        if self.detent.is_some() {
            reported(value).map(|_| ((value + 1.0) / 2.0).as_())
        } else {
            amount_of(value)
        }
    }

    /// The value at this share of the travel.
    pub(crate) fn value_at(self, travel: f32) -> f64 {
        let travel = f64::from(travel);
        if self.detent.is_some() {
            2.0 * travel - 1.0
        } else {
            travel
        }
    }
}

impl KnobInput {
    /// Where a knob without an owner to ask resets: the middle of its travel.
    pub(crate) const RESET: f32 = 0.5;

    /// The same dial at the value its owner reports, or nothing for a value
    /// outside the domain of an owned dial.
    pub(crate) fn at(self, value: f64) -> Option<Self> {
        let owned = self.owned?;
        owned.travel(value).map(|current| Self {
            current,
            owned: Some(OwnedInput { value, ..owned }),
            ..self
        })
    }

    /// An amount has no such middle.
    fn reset(self) -> Option<f32> {
        self.owned
            .is_none_or(|owned| owned.detent.is_some())
            .then_some(Self::RESET)
    }

    pub(super) fn scalar(self) -> Scalar {
        let step = |step| WheelStep {
            step,
            value: self.current,
        };
        let (track, shape) = match self.travel {
            Travel::Up { range, fine } => (
                Track::RelativeVertical {
                    range,
                    value: self.current,
                    fine: Some(fine),
                },
                CursorShape::ResizeV,
            ),
            Travel::Across => (Track::AbsoluteHorizontal, CursorShape::ResizeH),
        };
        let detent = self.owned.and_then(|owned| owned.detent);
        Scalar::builder()
            .track(track)
            .maybe_detent(detent.map(|detent| detent / 2.0))
            .hover(Hover::new(shape))
            .keys(step(self.key_step))
            .maybe_reset(self.reset())
            .wheel(step(self.wheel_step))
            .build()
    }
}

/// How a dial of a mode and an amount answers.
#[derive(Clone, Copy)]
pub(crate) struct RouteInput {
    /// The amount, unless the mode locks it.
    pub(crate) amount: Option<KnobInput>,
    pub(crate) disc: Disc,
    pub(crate) mode: Option<usize>,
    pub(crate) modes: usize,
    pub(crate) selector: DualRingSelector,
}

impl Descriptor {
    pub(crate) fn column_divider(path: String, value: f32, track: Track) -> Self {
        Self::ColumnDivider {
            path,
            current: value,
            scalar: Scalar::builder()
                .track(track)
                .hover(Hover::new(CursorShape::ResizeH))
                .build(),
        }
    }

    pub(crate) fn crossfader(path: String) -> Self {
        Self::Crossfader { path }
    }

    pub(crate) fn crossing(path: String) -> Self {
        Self::Crossing { path }
    }

    pub(crate) fn fader(
        path: String,
        hover: Hover,
        drag_step: Option<f64>,
        wheel: Option<WheelStep>,
    ) -> Self {
        Self::Fader {
            path,
            drag_step,
            scalar: Scalar::builder()
                .track(Track::AbsoluteHorizontal)
                .hover(hover)
                .maybe_wheel(wheel)
                .build(),
        }
    }

    pub(crate) fn hero_wave(
        path: String,
        scale: f32,
        progress: f32,
        visible: Range<f32>,
        wheel_positive: f32,
        wheel_non_positive: f32,
    ) -> Self {
        Self::HeroWave {
            path,
            scale,
            visible,
            wheel_positive,
            wheel_non_positive,
            progress: progress.clamp(0.0, 1.0),
        }
    }

    pub(crate) fn item(target: String, path: String, count: usize) -> Self {
        Self::Item {
            target,
            path,
            count,
        }
    }

    pub(super) const fn kind(&self) -> Kind {
        match self {
            Self::Activation { .. } => Kind::Activation,
            Self::Crossing { .. } => Kind::Crossing,
            Self::Segmented { .. } => Kind::Segmented,
            Self::Picker { .. } => Kind::Picker,
            Self::TextInput { .. } => Kind::TextInput,
            Self::Scroll { .. } => Kind::Scroll,
            Self::Item { .. } => Kind::Item,
            Self::ColumnDivider { .. } => Kind::ColumnDivider,
            Self::Fader { .. } => Kind::Fader,
            Self::Crossfader { .. } => Kind::Crossfader,
            Self::Knob { .. } => Kind::Knob,
            Self::Route { .. } => Kind::Route,
            Self::StereoMeter { .. } => Kind::StereoMeter,
            Self::VerticalVu { .. } => Kind::VerticalVu,
            Self::Wave { .. } => Kind::Wave,
            Self::HeroWave { .. } => Kind::HeroWave,
        }
    }

    pub(crate) fn knob(path: String, knob: KnobInput, owner: Option<KnobOwner>) -> Self {
        Self::Knob { path, knob, owner }
    }

    pub(super) fn path(&self) -> &str {
        match self {
            Self::Activation { path, .. }
            | Self::Crossing { path }
            | Self::Segmented { path, .. }
            | Self::Picker { path, .. }
            | Self::TextInput { path, .. }
            | Self::Scroll { path, .. }
            | Self::ColumnDivider { path, .. }
            | Self::Fader { path, .. }
            | Self::Crossfader { path }
            | Self::Knob { path, .. }
            | Self::Route { path, .. }
            | Self::StereoMeter { path }
            | Self::VerticalVu { path }
            | Self::Wave { path, .. }
            | Self::HeroWave { path, .. } => path,
            Self::Item { target, .. } => target,
        }
    }

    pub(crate) fn picker(path: String, item_count: usize, selected: Option<usize>) -> Self {
        Self::Picker {
            path,
            item_count,
            selected,
        }
    }

    pub(crate) fn pressable(path: String, presses: Presses) -> Self {
        Self::Activation {
            path,
            press: Press::Activate(presses),
            policy: None,
        }
    }

    pub(crate) fn route(path: String, route: RouteInput, owner: Option<KnobOwner>) -> Self {
        Self::Route { path, route, owner }
    }

    pub(crate) fn scroll(path: String, config: ScrollConfig) -> Self {
        Self::Scroll { path, config }
    }

    pub(crate) fn segmented(path: String, item_count: usize) -> Self {
        Self::Segmented { path, item_count }
    }

    /// A button at `path` that selects one item of the control at `owner`.
    pub(crate) fn select(path: String, owner: String, index: usize) -> Self {
        Self::Activation {
            path,
            press: Press::Select { owner, index },
            policy: None,
        }
    }

    pub(crate) fn stereo_meter(path: String) -> Self {
        Self::StereoMeter { path }
    }

    pub(crate) fn text_actions(path: String, texts: Vec<Option<String>>) -> Self {
        Self::Activation {
            path,
            press: Press::Texts(texts),
            policy: None,
        }
    }

    pub(crate) fn text_input(path: String, query: String, layout: TextInputLayout) -> Self {
        Self::TextInput {
            path,
            query,
            layout,
        }
    }

    pub(crate) fn vertical_vu(path: String) -> Self {
        Self::VerticalVu { path }
    }

    pub(crate) fn wave(path: String) -> Self {
        Self::Wave { path }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum EngineEvent {
    Scalar(f64),
    Activate,
    SecondaryActivate,
    DoubleActivate,
    Crossing(bool),
    Index(usize),
    Drag { event: DragEvent, index: usize },
    Text(String),
}

#[derive(Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) path: &'a str,
    pub(crate) hit: Hit,
    pub(crate) index: Option<usize>,
    pub(crate) native: bool,
    /// Ask the posed leaf to pick the point before routing to lower layers.
    pub(crate) delegated: bool,
    pub(crate) blocks: bool,
    pub(crate) parent: Option<&'a str>,
}

impl<'a> Target<'a> {
    pub(crate) const fn new(path: &'a str, hit: Hit) -> Self {
        Self {
            path,
            hit,
            native: false,
            delegated: false,
            blocks: false,
            parent: None,
            index: None,
        }
    }

    pub(crate) const fn item(path: &'a str, hit: Hit, index: usize) -> Self {
        Self {
            index: Some(index),
            ..Self::new(path, hit)
        }
    }

    pub(crate) fn layer(targets: &mut [Self]) {
        if let Some((first, rest)) = targets.split_first_mut() {
            first.blocks = first.hit.over() || rest.iter().any(|t| t.hit.over());
        }
    }

    pub(crate) const fn native(path: &'a str, hit: Hit) -> Self {
        Self {
            native: true,
            ..Self::new(path, hit)
        }
    }
}

pub(crate) struct Emission {
    pub(crate) child: Option<&'static str>,
    pub(crate) outcome: Outcome<EngineEvent>,
    pub(crate) path: String,
}
