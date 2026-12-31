use std::ops::Range;

use num_traits::cast::AsPrimitive;

pub(crate) use crate::render::document::Presses;
use crate::{
    atoms::knob::reported,
    interact::{
        CursorShape, Hit, Hover, Outcome, ScrollAxis, TextInputLayout,
        recognizers::{DragEvent, Scalar, Track, WheelStep},
    },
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
        /// The endpoint a signed dial turns.
        owner: Option<String>,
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
    pub(crate) drag_range: f32,
    pub(crate) fine_drag: f32,
    pub(crate) step: f32,
    pub(crate) owner_resets: bool,
    pub(crate) signed: Option<SignedInput>,
}

/// What a dial of two directions adds. Its travel runs from -1 to 1.
#[derive(Clone, Copy)]
pub(crate) struct SignedInput {
    pub(crate) detent: f32,
    /// Whether a press is a command of its own.
    pub(crate) presses: bool,
    /// The position as the owner reports it.
    pub(crate) position: f64,
}

impl SignedInput {
    /// The position at this share of the travel.
    pub(crate) fn position_at(travel: f32) -> f64 {
        2.0 * f64::from(travel) - 1.0
    }

    fn travel(position: f64) -> f32 {
        ((position + 1.0) / 2.0).as_()
    }
}

impl KnobInput {
    /// Where a knob without an owner to ask resets: the middle of its travel.
    pub(crate) const RESET: f32 = 0.5;

    /// The signed dial at the position its owner reports, or nothing for a
    /// position outside its domain.
    pub(crate) fn at(self, value: f64) -> Option<Self> {
        let signed = self.signed?;
        reported(value).map(|_| Self {
            current: SignedInput::travel(value),
            signed: Some(SignedInput {
                position: value,
                ..signed
            }),
            ..self
        })
    }

    pub(super) fn scalar(self) -> Scalar {
        let step = WheelStep {
            step: self.step,
            value: self.current,
        };
        Scalar::builder()
            .track(Track::RelativeVertical {
                range: self.drag_range,
                value: self.current,
                fine: Some(self.fine_drag),
            })
            .maybe_detent(self.signed.map(|signed| signed.detent / 2.0))
            .hover(Hover::new(CursorShape::ResizeV))
            .keys(step)
            .reset(Self::RESET)
            .wheel(step)
            .build()
    }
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
            Self::StereoMeter { .. } => Kind::StereoMeter,
            Self::VerticalVu { .. } => Kind::VerticalVu,
            Self::Wave { .. } => Kind::Wave,
            Self::HeroWave { .. } => Kind::HeroWave,
        }
    }

    pub(crate) fn knob(path: String, knob: KnobInput, owner: Option<String>) -> Self {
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

    pub(crate) fn scroll(path: String, config: ScrollConfig) -> Self {
        Self::Scroll { path, config }
    }

    pub(crate) fn segmented(path: String, item_count: usize) -> Self {
        Self::Segmented { path, item_count }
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
