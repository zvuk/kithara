use crate::{
    atoms::{
        bar::preset::{Preset, PresetData},
        button::{ButtonLabel, VisualState},
        deck::summary::{Loaded, Summary},
        design::{
            fader::Fader,
            select::{Select, SelectData},
            status_dot::{StatusDot, StatusDotData},
        },
        label::Telemetry,
        tab::TabLarge,
        wave::face::{Drawn, Wave},
    },
    draw::{DrawListBuilder, Rect},
    hosts::{icons::Mark, solve::Size},
    interact::Hit,
    shaping::TextContext,
};

/// Transient per-cell state owned by an indexed control adapter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct IndexedVisual {
    pub(crate) hovered: Option<usize>,
    pub(crate) pressed_origin: Option<usize>,
}

/// A neutral painter, drawn the same way by every host.
///
/// The skin is resolved when the painter is built. Everything that changes
/// while it is mounted arrives as `Data`. A host that keeps its widgets also
/// needs to be told when that data changes. See the `Retained` half of the
/// contract. Only such a host implements that half.
pub(crate) trait ControlPainter: Clone + PartialEq {
    type Data: Clone + PartialEq;

    /// Whether the pointer resting on or pressing the control changes what it
    /// draws, which decides if a host tracks those edges and repaints on them.
    const READS_POINTER: bool = false;

    fn artwork(_data: &Self::Data) -> Option<&crate::render::ArtFrame> {
        None
    }

    fn accessible_value(_data: &Self::Data) -> Option<&str> {
        None
    }

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        state: VisualState,
    );

    /// Draws with knowledge of the display scale factor; ordinary painters are
    /// scale-independent and delegate directly to [`Self::draw`].
    fn draw_at_scale(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        state: VisualState,
        _scale: f32,
    ) {
        self.draw(list, text, data, bounds, state);
    }

    fn draw_indexed(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _visual: IndexedVisual,
    ) {
        self.draw(list, text, data, bounds, VisualState::Idle);
    }

    /// The part of its box the pointer works, when that is not all of it.
    ///
    /// A fader is a rail with a caption beside it. The hand drives the rail
    /// alone. Measuring the gesture against the whole control would put the
    /// zero of the value under the caption. Only the painter knows where it put
    /// the rail, so it is asked rather than told.
    fn gripped(&self, _data: &Self::Data, hit: Hit) -> Hit {
        hit
    }

    fn index_at(&self, _data: &Self::Data, hit: &Hit, count: usize) -> Option<usize> {
        hit.uniform_horizontal_index(count)
    }

    /// How big it is, on the axes it settles for itself.
    ///
    /// A zero on an axis means the painter has no opinion there. The row then
    /// decides. Both hosts already do that with a leaf that does not measure.
    /// Only the painters whose host length can answer `Shrink` or a measured
    /// `Fixed` need this. The rest fill what they are given.
    fn measure(&self, _text: &mut TextContext, _data: &Self::Data) -> Size {
        Size::ZERO
    }

    fn visual(&self, state: VisualState) -> VisualState {
        state
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Labelled {
    pub(crate) label: String,
    pub(crate) active: bool,
}

#[derive(Clone, PartialEq)]
pub(crate) struct NavData {
    pub(crate) mark: Mark,
    pub(crate) label: String,
    pub(crate) active: bool,
}

impl ControlPainter for TabLarge {
    type Data = Labelled;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, &data.label, data.active, bounds);
    }

    fn measure(&self, text: &mut TextContext, data: &Self::Data) -> Size {
        let (width, height) = self.intrinsic_size(text, &data.label);
        Size::new(width, height)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct Captioned {
    pub(crate) label: Option<String>,
    pub(crate) value: Option<f32>,
}

impl ControlPainter for Fader {
    type Data = Captioned;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _state: VisualState,
    ) {
        if let Some(value) = data.value {
            self.paint(list, text, value, data.label.as_deref(), bounds);
        }
    }

    fn gripped(&self, data: &Self::Data, hit: Hit) -> Hit {
        if data.value.is_none() {
            return hit.exclude();
        }
        if let Some((_, mask)) = &self.curve {
            return mask.admit(hit);
        }
        Hit::new(hit.at(), self.rail(hit.area(), data.label.is_some()))
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct ButtonData {
    pub(crate) label: ButtonLabel<String>,
    pub(crate) active: bool,
}

impl ControlPainter for Select {
    type Data = SelectData;

    fn accessible_value(data: &Self::Data) -> Option<&str> {
        Some(&data.label)
    }

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &SelectData,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, &data.label, bounds);
    }

    fn measure(&self, text: &mut TextContext, data: &Self::Data) -> Size {
        let width = if data.options.is_empty() {
            self.width(text, [data.label.as_str()])
        } else {
            self.width(text, data.options.iter().map(String::as_str))
        };
        Size::new(width, 0.0)
    }
}

impl ControlPainter for StatusDot {
    type Data = StatusDotData;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &StatusDotData,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint_with_state(list, text, &data.label, bounds, data.active);
    }

    fn measure(&self, text: &mut TextContext, data: &StatusDotData) -> Size {
        Size::new(self.intrinsic_width(text, &data.label), 0.0)
    }
}

#[derive(Clone, PartialEq)]
pub(crate) struct CellData {
    pub(crate) label: Option<String>,
    pub(crate) highlighted: bool,
}

impl ControlPainter for Preset {
    type Data = PresetData;

    const READS_POINTER: bool = true;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, data, bounds, IndexedVisual::default());
    }

    fn draw_indexed(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        visual: IndexedVisual,
    ) {
        self.paint(list, text, data, bounds, visual);
    }

    fn index_at(&self, data: &Self::Data, hit: &Hit, _count: usize) -> Option<usize> {
        self.hit_index(data, hit.area(), hit.inside()?)
    }
}

impl ControlPainter for Wave {
    type Data = Drawn;

    const READS_POINTER: bool = true;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        state: VisualState,
    ) {
        self.paint(list, text, data, bounds, matches!(state, VisualState::Idle));
    }

    fn draw_at_scale(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        state: VisualState,
        scale: f32,
    ) {
        self.paint_at_scale(
            list,
            text,
            data,
            bounds,
            matches!(state, VisualState::Idle),
            scale,
        );
    }
}

impl ControlPainter for Summary {
    type Data = Loaded;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, data, bounds);
    }

    fn measure(&self, text: &mut TextContext, data: &Self::Data) -> Size {
        Size::new(self.intrinsic_width(text, data), 0.0)
    }
}

impl ControlPainter for Telemetry {
    type Data = f64;

    fn draw(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &Self::Data,
        bounds: Rect,
        _state: VisualState,
    ) {
        self.paint(list, text, &self.format(*data), bounds);
    }

    fn measure(&self, text: &mut TextContext, data: &Self::Data) -> Size {
        Size::new(self.intrinsic_width(text, &self.format(*data)), 0.0)
    }
}
