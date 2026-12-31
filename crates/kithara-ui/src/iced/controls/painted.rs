use std::cell::{Cell, RefCell};

use iced::{
    Element, Event, Length, Rectangle, Renderer, Size as IcedSize, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        graphics::geometry::Renderer as _,
        layout::{self, Layout, Node},
        renderer,
        widget::{
            Operation, Tree,
            tree::{State, Tag},
        },
    },
    event::Status,
    keyboard,
    mouse::{Cursor, Interaction},
    widget::canvas::Action,
    window,
};
use kithara_platform::{sync::Arc, time::Instant};

use crate::{
    atoms::{
        button::VisualState,
        painter::{ControlPainter, IndexedVisual},
        picture::illustrated::Illustrated,
    },
    backends::{layer_ranges, rect_rectangle, replay_slice_ordered_in},
    draw::{DrawBuffers, DrawList, DrawListBuilder, Rect, Transform, ink, union},
    hosts::{
        controls::{Drag, Grip, IndexEvent, IndexPress, Indexing, Press, Span},
        event::{control_event, span_event},
        hosted::finite_scale,
    },
    iced::{
        controls::{Marked, Marks, Probe, snapped},
        immediate::cache,
        paint::PainterLength,
        table::local_rect,
        tree::{
            activate,
            geometry::{Pick, Picked, PressKind},
            publish, scalar,
        },
    },
    interact::{
        CursorShape, Hit, Hover, Input, Outcome, PointerInput, iced as iced_interact,
        recognizers::{Crossing, Scalar, ScalarState, Span as SpanRecognizer, SpanState, click},
    },
    render::{Published, Skin, presentation::Recording},
    shaping::{TextContext, TextResources},
};

/// One neutral painter drawn straight into an iced canvas.
///
/// Both hosts replay the same [`DrawList`], so one adapter serves all controls.
/// Each painter defines appearance, so hosts do not override it.
pub(crate) struct Paint<'skin, Painter>
where
    Painter: PainterLength,
{
    pub(in crate::iced) binding: Option<&'skin Arc<crate::view::Routes>>,
    recording: Option<Recording>,
    text_resources: &'skin TextResources,
    data: Painter::Data,
    pools: Option<DrawBuffers>,
    painter: Painter,
    stretch: bool,
    transform: Transform,
}

/// Pointer state for a control this frame. Stores one state for the whole
/// control, or one state per cell for cell-based controls.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Visual {
    Indexed(IndexedVisual),
    Whole(VisualState),
}

/// All inputs to [`ControlPainter::draw`]: painter, data, bounds, pointer and
/// pose. Derived equality covers the arguments themselves rather than a digest,
/// so newly read data cannot be omitted from the key. Type parameters share one
/// shape between `PaintKey<&Painter, &Data>` probes and `PaintKey<Painter, Data>`
/// stored keys; struct-literal conversions require every field.
#[derive(PartialEq)]
pub(crate) struct PaintKey<Painter, Data> {
    data: Data,
    painter: Painter,
    bounds: Rect,
    scale_bits: u32,
    transform: Transform,
    visual: Visual,
}

pub(crate) type ControlKey<Painter> = PaintKey<Painter, <Painter as ControlPainter>::Data>;
type ControlState<Painter> = PaintState<ControlKey<Painter>, Painter>;
type ControlProbe<'a, Painter> = PaintKey<&'a Painter, &'a <Painter as ControlPainter>::Data>;

impl<Painter, Data> PaintKey<Painter, Data> {
    fn probe(&self) -> PaintKey<&Painter, &Data> {
        PaintKey {
            bounds: self.bounds,
            data: &self.data,
            painter: &self.painter,
            scale_bits: self.scale_bits,
            transform: self.transform,
            visual: self.visual,
        }
    }
}

impl<Painter, Data> Probe for PaintKey<&Painter, &Data>
where
    Painter: Clone + PartialEq,
    Data: Clone + PartialEq,
{
    type Key = PaintKey<Painter, Data>;

    fn holds(&self, key: &Self::Key) -> bool {
        *self == key.probe()
    }

    fn keep(self) -> Self::Key {
        PaintKey {
            bounds: self.bounds,
            data: self.data.clone(),
            painter: self.painter.clone(),
            scale_bits: self.scale_bits,
            transform: self.transform,
            visual: self.visual,
        }
    }
}

/// What one painted canvas keeps between frames: the shaping context, and the
/// picture it drew kept beside the key it was drawn from.
pub(crate) struct PaintState<Key, Painter = ()>
where
    Key: PartialEq,
{
    marks: Marks<Key>,
    painter: RefCell<Option<Painter>>,
    scale: Cell<f32>,
    text: RefCell<Option<TextContext>>,
}

pub(crate) fn record<Key: PartialEq, Painter>(
    state: &PaintState<Key, Painter>,
    recording: &Recording,
    bounds: Rectangle,
    transform: Transform,
) {
    state
        .marks
        .drawn(|_, list| recording.keep_transformed(bounds.into(), list, transform));
}

impl<Key, Painter> Default for PaintState<Key, Painter>
where
    Key: PartialEq,
{
    fn default() -> Self {
        Self {
            marks: Marks::default(),
            painter: RefCell::default(),
            scale: Cell::new(1.0),
            text: RefCell::default(),
        }
    }
}

impl<Key, Painter> PaintState<Key, Painter>
where
    Key: PartialEq,
{
    /// Builds the picture only when the key it hangs on moved, and reports what
    /// the frame cost. A control nothing touched is not drawn again at all,
    /// which is the saving the retained host gets from its own invalidation.
    pub(crate) fn mark<Asked>(&self, probe: Asked, build: impl FnOnce() -> DrawList) -> Marked
    where
        Asked: Probe<Key = Key>,
    {
        self.marks.mark(probe, build)
    }

    /// Replays the kept picture at `bounds`, tessellating it only when the
    /// geometry behind it was dropped. Nothing at all before the first
    /// [`Self::mark`].
    ///
    /// `region` clips where the picture can draw. It matches the box unless a
    /// pose moved the drawing outside.
    pub(crate) fn replay(
        &self,
        renderer: &mut Renderer,
        bounds: Rectangle,
        region: impl FnOnce(&DrawList) -> Rectangle,
        resources: &TextResources,
    ) {
        self.marks.drawn_layers(|geometry, extra_layers, list| {
            let region = region(list);
            let inner = Rect {
                h: region.height,
                w: region.width,
                x: region.x,
                y: region.y,
            };
            let ranges = layer_ranges(list);
            renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                if ranges.len() <= 1 {
                    if let Some(range) = ranges.into_iter().next() {
                        let drawn = geometry.draw_with_bounds(renderer, region, |frame| {
                            replay_slice_ordered_in(
                                &list.commands()[range],
                                frame,
                                resources,
                                inner,
                            );
                        });
                        renderer.draw_geometry(drawn);
                    }
                } else {
                    let mut extra = extra_layers.borrow_mut();
                    extra.resize_with(ranges.len().saturating_sub(1), cache::canvas);
                    for (index, range) in ranges.into_iter().enumerate() {
                        let cache = if index == 0 {
                            geometry
                        } else {
                            &extra[index - 1]
                        };
                        let drawn = cache.draw_with_bounds(renderer, region, |frame| {
                            replay_slice_ordered_in(
                                &list.commands()[range],
                                frame,
                                resources,
                                inner,
                            );
                        });
                        renderer.with_layer(region, |renderer| {
                            renderer.draw_geometry(drawn);
                        });
                    }
                }
            });
        });
    }

    pub(crate) fn shaped<T>(
        &self,
        resources: &TextResources,
        with: impl FnOnce(&mut TextContext) -> T,
    ) -> T {
        let mut text = self.text.borrow_mut();
        with(text.get_or_insert_with(|| resources.into()))
    }
}

/// Keeps shaping bound to the skin's exact immutable resource owner.
pub(crate) fn shaped_with_resources<T>(
    kept: &RefCell<Option<(Arc<TextResources>, TextContext)>>,
    resources: &Arc<TextResources>,
    with: impl FnOnce(&mut TextContext) -> T,
) -> T {
    let mut kept = kept.borrow_mut();
    if kept
        .as_ref()
        .is_some_and(|(owner, _)| !Arc::ptr_eq(owner, resources))
    {
        *kept = None;
    }
    let (_, text) =
        kept.get_or_insert_with(|| (Arc::clone(resources), TextContext::from(resources.as_ref())));
    with(text)
}

impl<'skin, Painter> Paint<'skin, Painter>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    fn build_draw_list(
        &self,
        state: &ControlState<Painter>,
        draw: impl FnOnce(&Painter, &mut DrawListBuilder, &mut TextContext),
    ) -> DrawList {
        let mut text = state.text.borrow_mut();
        let text = text.get_or_insert_with(|| self.text_resources.into());
        let mut kept = state.painter.borrow_mut();
        if kept
            .as_ref()
            .is_some_and(|painter| painter != &self.painter)
        {
            *kept = None;
        }
        let painter = kept.get_or_insert_with(|| self.painter.clone());
        let mut builder = self
            .pools
            .as_ref()
            .map_or_else(DrawListBuilder::default, DrawBuffers::list);
        builder.transformed(self.transform, |builder| draw(painter, builder, text));
        builder.finish()
    }

    fn cursor(&self, cursor: Cursor) -> Cursor {
        self.recording.as_ref().map_or(cursor, |r| r.cursor(cursor))
    }

    pub(crate) fn draw_list(
        &self,
        state: &ControlState<Painter>,
        bounds: Rect,
        visual: VisualState,
    ) -> DrawList {
        let scale = state.scale.get();
        self.build_draw_list(state, |painter, builder, text| {
            painter.draw_at_scale(builder, text, &self.data, bounds, visual, scale);
        })
    }

    fn index_at(&self, hit: &Hit, count: usize) -> Option<usize> {
        self.painter.index_at(&self.data, hit, count)
    }

    pub(crate) fn indexed_draw_list(
        &self,
        state: &ControlState<Painter>,
        bounds: Rect,
        visual: IndexedVisual,
    ) -> DrawList {
        self.build_draw_list(state, |painter, builder, text| {
            painter.draw_indexed(builder, text, &self.data, bounds, visual);
        })
    }

    /// The arguments this painter is about to draw from, named whole so that
    /// the next frame can ask whether any of them moved. Borrowed rather than
    /// copied: the frame that holds must not pay for what it drew from just to
    /// learn that it held.
    fn key(&self, bounds: Rect, scale: f32, visual: Visual) -> ControlProbe<'_, Painter> {
        PaintKey {
            bounds,
            visual,
            data: &self.data,
            painter: &self.painter,
            scale_bits: scale.to_bits(),
            transform: self.transform,
        }
    }

    fn length(&self) -> (Length, Length) {
        let size = PainterLength::length(&self.painter);
        let width = if self.stretch {
            Length::Fill
        } else {
            size.width.into()
        };
        (width, size.height.into())
    }

    fn node(&self, state: &ControlState<Painter>, limits: &layout::Limits) -> Node {
        let (width, height) = self.length();
        let mut text = state.text.borrow_mut();
        let text = text.get_or_insert_with(|| self.text_resources.into());
        let measured = self.painter.measure(text, &self.data);
        Node::new(limits.resolve(
            width,
            height,
            IcedSize::new(measured.width, measured.height),
        ))
    }

    /// Replays the painter into the renderer at the box the layout gave it.
    ///
    /// The kept geometry is dropped only when the drawn list changed, so a
    /// control that did not change is not tessellated again.
    fn paint_visual_into(
        &self,
        state: &ControlState<Painter>,
        renderer: &mut Renderer,
        bounds: Rectangle,
        visual: Visual,
    ) {
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }
        let bounds = snapped(bounds);
        let local = local_rect(bounds);
        state.mark(
            self.key(local, state.scale.get(), visual),
            || match visual {
                Visual::Indexed(visual) => self.indexed_draw_list(state, local, visual),
                Visual::Whole(visual) => self.draw_list(state, local, visual),
            },
        );
        if let Some(recording) = &self.recording {
            record(state, recording, bounds, self.transform);
        } else {
            self.replay_into(state, renderer, bounds);
        }
    }

    pub(crate) fn pooled(
        painter: Painter,
        data: Painter::Data,
        skin: &'skin Skin,
        pools: &DrawBuffers,
    ) -> Self {
        Self {
            binding: None,
            data,
            painter,
            pools: Some(pools.clone()),
            stretch: false,
            recording: None,
            text_resources: skin.text_resources.as_ref(),
            transform: Transform::IDENTITY,
        }
    }

    /// Offsets everything this control draws, without moving the box it draws
    /// into or the region that answers the pointer.
    #[must_use]
    pub(crate) const fn posed(mut self, transform: Transform) -> Self {
        self.transform = transform;
        self
    }

    #[must_use]
    pub(crate) const fn stretch(mut self, stretch: bool) -> Self {
        self.stretch = stretch;
        self
    }

    pub(crate) fn recording(mut self, recording: Option<Recording>) -> Self {
        self.recording = recording;
        self
    }

    fn replay_into(
        &self,
        state: &ControlState<Painter>,
        renderer: &mut Renderer,
        bounds: Rectangle,
    ) {
        state.replay(
            renderer,
            bounds,
            |list| paint_region(self.transform, bounds.size(), list),
            self.text_resources,
        );
    }

    pub(crate) fn view(self) -> Element<'skin, Published> {
        Element::new(self)
    }
}

/// The replay clip includes posed ink outside the allocation.
pub(crate) fn paint_region(transform: Transform, size: IcedSize, list: &DrawList) -> Rectangle {
    let local = Rect {
        x: 0.0,
        y: 0.0,
        w: size.width,
        h: size.height,
    };
    if transform.is_identity() {
        return Rectangle::with_size(size);
    }
    rect_rectangle(ink(list).map_or(local, |ink| union(local, ink)))
}

/// Pointer state for a painter mounted without a gesture. Engine-driven
/// controls still respond visually under the pointer, without handling clicks
/// directly.
fn hovered(reads_pointer: bool, bounds: Rectangle, cursor: Cursor) -> VisualState {
    if reads_pointer && iced_interact::hit(bounds, cursor).over() {
        VisualState::Hovered
    } else {
        VisualState::Idle
    }
}

impl<Painter> IcedWidget<Published, Theme, Renderer> for Paint<'_, Painter>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let cursor = self.cursor(cursor);
        self.paint_visual_into(
            tree.state.downcast_ref::<ControlState<Painter>>(),
            renderer,
            bounds,
            Visual::Whole(
                self.painter
                    .visual(hovered(Painter::READS_POINTER, bounds, cursor)),
            ),
        );
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        self.node(tree.state.downcast_ref::<ControlState<Painter>>(), limits)
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        if let Some(value) = Painter::accessible_value(&self.data) {
            operation.text(None, layout.bounds(), value);
        }
    }

    fn size(&self) -> IcedSize<Length> {
        let (width, height) = self.length();
        IcedSize::new(width, height)
    }

    fn state(&self) -> State {
        State::new(ControlState::<Painter>::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<ControlState<Painter>>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        _layout: Layout<'_>,
        _cursor: Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        _shell: &mut Shell<'_, Published>,
        _viewport: &Rectangle,
    ) {
        if let Event::Window(window::Event::Rescaled(scale)) = event
            && let Some(scale) = finite_scale(*scale)
        {
            tree.state
                .downcast_ref::<ControlState<Painter>>()
                .scale
                .set(scale);
        }
    }
}

impl<'skin, Painter> From<Paint<'skin, Painter>> for Element<'skin, Published>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    fn from(paint: Paint<'skin, Painter>) -> Self {
        Self::new(paint)
    }
}

/// Painted control wrapper that also handles press, drag, index, or span gestures.
pub(crate) struct Gesture<'skin, Painter>
where
    Painter: PainterLength,
{
    paint: Paint<'skin, Painter>,
    recognize: Recognize<Painter::Data>,
    path: String,
}

enum Recognize<Data> {
    Press,
    Drag(Box<Dragging>),
    Index {
        count: usize,
        map: Option<IndexEvent<Data>>,
    },
    /// An interval drag, which publishes under whichever of its two ends the
    /// press took rather than under the control's own path.
    Span(Box<SpanRecognizer>),
}

/// A mounted scalar drag: the recognizer, and the description it was built from
///  - which is what says how the published value is rounded.
struct Dragging {
    spec: Drag,
    recognizer: Scalar,
}

#[derive_where::derive_where(Default)]
pub(crate) struct GestureState<Painter>
where
    Painter: PainterLength,
{
    binding: Option<Arc<crate::view::Routes>>,
    path: String,
    crossing: Crossing,
    index: IndexPress,
    paint: ControlState<Painter>,
    press: Press,
    drag: ScalarState,
    span: SpanState,
}

pub(crate) fn blur_artwork(tree: &mut Tree) {
    if tree.tag == Tag::of::<GestureState<Illustrated>>() {
        tree.state
            .downcast_mut::<GestureState<Illustrated>>()
            .press
            .clear_focus();
    }
}

impl<'skin, Painter> Gesture<'skin, Painter>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    pub(crate) fn drag(path: &str, paint: Paint<'skin, Painter>, drag: Drag) -> Self {
        Self {
            paint,
            path: path.to_owned(),
            recognize: Recognize::Drag(Box::new(Dragging {
                recognizer: drag.recognizer(),
                spec: drag,
            })),
        }
    }

    fn gripped(&self, hit: Hit) -> Hit {
        let hit = if self.paint.recording.is_some() {
            hit
        } else {
            hit.unapply(self.paint.transform)
        };
        self.paint.painter.gripped(&self.paint.data, hit)
    }

    /// Whether this leaf takes a press at `pointer`, by its own recognizer.
    fn accepts_press(&self, pointer: PointerInput, bounds: Rectangle) -> bool {
        if !pointer.presses_primary()
            || Painter::artwork(&self.paint.data).is_some_and(|frame| frame.disabled)
        {
            return false;
        }
        let input = Input::Pointer(pointer);
        let hit = Hit::new(pointer.at, bounds.into());
        match &self.recognize {
            Recognize::Press => click::on_input(input, &hit).is_captured(),
            Recognize::Drag(_) => self.gripped(hit).inside().is_some(),
            Recognize::Index { count, .. } => self.paint.index_at(&hit, *count).is_some(),
            Recognize::Span(span) => span
                .on_input(&mut SpanState::default(), input, &self.gripped(hit))
                .is_captured(),
        }
    }

    pub(crate) fn index(
        path: &str,
        paint: Paint<'skin, Painter>,
        count: usize,
        map: Option<IndexEvent<Painter::Data>>,
    ) -> Self {
        Self {
            paint,
            path: path.to_owned(),
            recognize: Recognize::Index { count, map },
        }
    }

    fn indexed_cursor(&self, hit: &Hit, count: usize) -> CursorShape {
        self.paint
            .index_at(hit, count)
            .map_or(CursorShape::None, |_| CursorShape::Pointer)
    }

    fn indexed_input(
        &self,
        state: &mut GestureState<Painter>,
        input: Input<'_>,
        hit: &Hit,
        count: usize,
        map: Option<IndexEvent<Painter::Data>>,
    ) -> (bool, Outcome<Published>) {
        let index = self.paint.index_at(hit, count);
        Indexing::new(&self.paint.data, &self.path, map).on_input(&mut state.index, input, index)
    }

    /// Processes one input event without a shell; returns an action or a redraw request.
    pub(crate) fn on_input(
        &self,
        state: &mut GestureState<Painter>,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Published>> {
        if matches!(
            event,
            Event::Keyboard(keyboard::Event::KeyPressed { repeat: true, .. })
        ) && Painter::artwork(&self.paint.data).is_some()
        {
            return None;
        }
        if matches!(event, Event::Window(window::Event::Unfocused)) {
            state.press.clear_focus();
        }
        let mut input = iced_interact::input(event)?;
        let cursor = self.paint.cursor(cursor);
        if let Input::Pointer(p) = &mut input
            && p.at.is_some()
        {
            p.at = cursor.position().map(Into::into);
        }
        let hit = iced_interact::hit(bounds, cursor);
        let mut repaint = false;
        if Painter::READS_POINTER && !matches!(&self.recognize, Recognize::Index { .. }) {
            repaint = state.follow(input, &hit);
        }
        if let Some(frame) = Painter::artwork(&self.paint.data)
            && let Some(result) = state
                .press
                .artwork(frame, &mut state.index, input, &hit, false)
        {
            return publish(result.map(|action| control_event(&self.path, action)))
                .or_else(|| repaint.then(Action::request_redraw));
        }
        let action = match &self.recognize {
            Recognize::Press => activate(&self.path, click::on_input(input, &hit)),
            Recognize::Drag(drag) => scalar(
                &self.path,
                drag.recognizer
                    .on_input(&mut state.drag, input, &self.gripped(hit), Instant::now())
                    .map(|value| drag.spec.published(input, value)),
            ),
            Recognize::Index { count, map } => {
                let (changed, outcome) = self.indexed_input(state, input, &hit, *count, *map);
                repaint = Painter::READS_POINTER && changed;
                publish(outcome)
            }
            Recognize::Span(span) => publish(
                span.on_input(&mut state.span, input, &self.gripped(hit))
                    .map(|(edge, value)| span_event(&self.path, edge, value)),
            ),
        };
        action.or_else(|| repaint.then(Action::request_redraw))
    }

    pub(crate) fn press(path: &str, paint: Paint<'skin, Painter>) -> Self {
        Self {
            paint,
            path: path.to_owned(),
            recognize: Recognize::Press,
        }
    }

    pub(crate) fn span(path: &str, paint: Paint<'skin, Painter>, span: Span) -> Self {
        Self {
            paint,
            path: path.to_owned(),
            recognize: Recognize::Span(Box::new(span.recognizer())),
        }
    }

    pub(crate) fn view(self) -> Element<'skin, Published> {
        Element::new(self)
    }

    pub(crate) fn with_grip(
        path: &str,
        paint: Paint<'skin, Painter>,
        grip: Grip,
        index_event: Option<IndexEvent<Painter::Data>>,
    ) -> Element<'skin, Published> {
        match grip {
            Grip::None => return paint.view(),
            Grip::Press => Self::press(path, paint),
            Grip::Drag(drag) => Self::drag(path, paint, drag),
            Grip::Index { count } => Self::index(path, paint, count, index_event),
            Grip::Span(span) => Self::span(path, paint, span),
        }
        .view()
    }
}

impl<Painter> IcedWidget<Published, Theme, Renderer> for Gesture<'_, Painter>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_ref::<GestureState<Painter>>();
        let same = match (&state.binding, self.paint.binding) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        let recording = &self.paint.recording;
        let blocked = recording.as_ref().is_some_and(Recording::blocked);
        if blocked || !same || state.path != self.path {
            tree.state = self.state();
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: Cursor,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<GestureState<Painter>>();
        let visual = match &self.recognize {
            Recognize::Index { .. } => Visual::Indexed(
                state
                    .press
                    .indexed_visual(&state.index, Painter::artwork(&self.paint.data)),
            ),
            _ => Visual::Whole(state.press.visual()),
        };
        self.paint
            .paint_visual_into(&state.paint, renderer, layout.bounds(), visual);
    }

    fn layout(&mut self, tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> Node {
        self.paint.node(
            &tree.state.downcast_ref::<GestureState<Painter>>().paint,
            limits,
        )
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> Interaction {
        let state = tree.state.downcast_ref::<GestureState<Painter>>();
        let cursor = self.paint.cursor(cursor);
        let hit = iced_interact::hit(layout.bounds(), cursor);
        let recording = &self.paint.recording;
        if recording.as_ref().is_some_and(Recording::excluded)
            || Painter::artwork(&self.paint.data).is_some_and(|frame| frame.disabled)
        {
            return Interaction::None;
        }
        match &self.recognize {
            Recognize::Press => Hover::new(CursorShape::Pointer)
                .cursor(state.press.is_pressed(), &hit)
                .into(),
            Recognize::Drag(drag) => drag
                .recognizer
                .cursor(&state.drag, &self.gripped(hit))
                .into(),
            Recognize::Index { count, .. } => self.indexed_cursor(&hit, *count).into(),
            Recognize::Span(span) => span.cursor(&state.span, &self.gripped(hit)).into(),
        }
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        _renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let bounds = layout.bounds();
        let Some(mut probe) = Pick::request(operation, bounds) else {
            if self.paint.recording.is_some() {
                let mut retire = crate::iced::tree::Retire(None);
                operation.custom(None, bounds, &mut retire);
                if retire.0.is_some() {
                    tree.state = self.state();
                }
            }
            return;
        };
        if let Some(r) = &self.paint.recording {
            if r.excluded() {
                return;
            }
            probe.pointer.at = r.point();
        }
        if self.accepts_press(probe.pointer, bounds) {
            let kind = if matches!(&self.recognize, Recognize::Press) {
                PressKind::Activation
            } else {
                PressKind::Control
            };
            Pick::report(operation, bounds, Picked::control(&self.path, kind));
        }
    }

    fn size(&self) -> IcedSize<Length> {
        IcedWidget::<Published, Theme, Renderer>::size(&self.paint)
    }

    fn state(&self) -> State {
        State::new(GestureState::<Painter> {
            binding: self.paint.binding.cloned(),
            path: self.path.clone(),
            ..Default::default()
        })
    }

    fn tag(&self) -> Tag {
        Tag::of::<GestureState<Painter>>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<GestureState<Painter>>();
        if let Event::Window(window::Event::Rescaled(scale)) = event
            && let Some(scale) = finite_scale(*scale)
        {
            state.paint.scale.set(scale);
        }
        if self.paint.recording.as_ref().is_some_and(|r| {
            r.blocked() || (r.excluded() && matches!(event, Event::Mouse(_) | Event::Touch(_)))
        }) && !matches!(event, Event::Window(_))
        {
            if matches!(event, Event::Mouse(iced::mouse::Event::CursorMoved { .. }))
                && let Some(input) = iced_interact::input(event)
                && state.follow(
                    input,
                    &iced_interact::hit(layout.bounds(), Cursor::Unavailable),
                )
            {
                shell.request_redraw();
            }
            return;
        }
        let Some(action) = self.on_input(state, event, layout.bounds(), cursor) else {
            return;
        };
        let (message, redraw, status) = action.into_inner();
        shell.request_redraw_at(redraw);
        if let Some(message) = message {
            shell.publish(message);
        }
        if status == Status::Captured {
            shell.capture_event();
        }
    }
}

impl<'skin, Painter> From<Gesture<'skin, Painter>> for Element<'skin, Published>
where
    Painter: PainterLength + 'static,
    Painter::Data: 'static,
{
    fn from(gesture: Gesture<'skin, Painter>) -> Self {
        Self::new(gesture)
    }
}

impl<Painter> GestureState<Painter>
where
    Painter: PainterLength,
{
    /// Follows the pointer over and onto the control, answering whether the
    /// painter now draws something else. Crossing and pressing are recognised
    /// rather than read off the raw event, so a leaf agrees with the engine
    /// about what those words mean.
    fn follow(&mut self, input: Input<'_>, hit: &Hit) -> bool {
        let crossed = self
            .crossing
            .on_input(input, hit)
            .value()
            .is_some_and(|over| self.press.hover(over));
        self.press.press(input, hit) || crossed
    }
}

#[cfg(all(test, feature = "masonry"))]
mod tests {
    use std::rc::Rc;

    use iced::mouse;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{
            bar::preset::{Preset, PresetData},
            button::{Button, ButtonConfig, ButtonLabel},
            design::{
                cell::Cell,
                crossfader::{Crossfader, Drawn},
                fader::Fader,
                meter::Meter,
                status_dot::{StatusDot, StatusDotData},
                swatch::Swatch,
            },
            icon::glyph::{Glyph, GlyphData},
            knob::{Knob, KnobData},
            nav_item::NavItem,
            painter::{ButtonData, Captioned, CellData, Labelled, NavData},
            tab::TabLarge,
            toggle::Binary,
            vu::{StereoMeter, VerticalVu},
        },
        builtin,
        draw::Pt,
        hosts::controls::{Draws, Grip},
        interact::{PointerPhase, mouse as pointer_input},
        masonry::retained::{MasonryControl, Painted, controls::Retained, custom::HostAction},
        module::{ButtonStyle, FaderStyle, IconName, KnobOrigin, KnobStyle, TabSide, Tone},
        mount,
        render::{ReadValue, Reads, StereoLevels, document::probe},
        skin::ColorRole,
    };

    mod consts {
        use super::StereoLevels;

        pub(super) const LEVELS: StereoLevels = StereoLevels {
            l: 0.6,
            r: 0.4,
            volume: 0.8,
        };
    }

    struct NoReads;

    impl Reads for NoReads {
        fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
            None
        }
    }

    fn preset_data(active: Option<usize>) -> PresetData {
        let mut data = mount::Preset::snapshot(probe(&NoReads));
        data.active = active;
        data
    }

    /// Draws one painter idle through both hosts and asserts the two draw
    /// lists match. `make` builds a fresh `(painter, data)` pair on every call
    /// so each host draws from its own instance.
    fn assert_idle_parity<Painter>(
        label: &str,
        bounds: Rect,
        make: impl Fn() -> (Painter, Painter::Data),
    ) -> DrawList
    where
        Painter: PainterLength + Retained + 'static,
        Painter::Data: 'static,
    {
        let skin = builtin::skin();

        let (painter, data) = make();
        let iced = Paint::pooled(painter, data, skin, &DrawBuffers::default()).draw_list(
            &PaintState::default(),
            bounds,
            VisualState::Idle,
        );

        let (painter, data) = make();
        let mut masonry = Painted::pooled(painter, data, skin, &DrawBuffers::default());

        assert_eq!(
            iced,
            MasonryControl::draw_list(&mut masonry, bounds),
            "{label}"
        );

        iced
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_preset_states() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: skin.global_bar.height,
            w: skin.global_bar.selector_width,
            x: 0.0,
            y: 0.0,
        };
        let iced_bounds = Rectangle {
            height: bounds.h,
            width: bounds.w,
            x: bounds.x,
            y: bounds.y,
        };
        let hit = |x| Hit::new(Some(Pt { x, y: 20.0 }), bounds);
        let input = |phase, x| Input::Pointer(pointer_input(phase, Some(Pt { x, y: 20.0 })));
        let map = mount::Preset.index_event();
        for active in [None, Some(0), Some(1)] {
            let immediate = Gesture::index(
                "bar/presets",
                Paint::pooled(
                    Preset::new(skin),
                    preset_data(active),
                    skin,
                    &DrawBuffers::default(),
                ),
                2,
                map,
            );
            let iced_state = GestureState::default();
            let mut masonry = Painted::pooled(
                Preset::new(skin),
                preset_data(active),
                skin,
                &DrawBuffers::default(),
            )
            .interactive(
                Grip::Index { count: 2 },
                "bar/presets".to_owned(),
                Rc::new(HostAction::new),
                map,
            );
            assert_eq!(
                immediate.paint.indexed_draw_list(
                    &iced_state.paint,
                    bounds,
                    iced_state.index.visual(),
                ),
                masonry.draw_list(bounds)
            );
        }

        let mut masonry = Painted::pooled(
            Preset::new(skin),
            preset_data(Some(0)),
            skin,
            &DrawBuffers::default(),
        )
        .interactive(
            Grip::Index { count: 2 },
            "bar/presets".to_owned(),
            Rc::new(HostAction::new),
            map,
        );
        let immediate = Gesture::index(
            "bar/presets",
            Paint::pooled(
                Preset::new(skin),
                preset_data(Some(0)),
                skin,
                &DrawBuffers::default(),
            ),
            2,
            map,
        );
        let mut iced_state = GestureState::default();

        assert_eq!(
            immediate
                .paint
                .indexed_draw_list(&iced_state.paint, bounds, iced_state.index.visual(),),
            masonry.draw_list(bounds)
        );

        let first = bounds.w / 4.0;
        let iced_first = iced::Point::new(first, 20.0);
        let _ = immediate.on_input(
            &mut iced_state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: iced_first,
            }),
            iced_bounds,
            Cursor::Available(iced_first),
        );
        let _ = masonry.input(input(PointerPhase::Move, first), &hit(first));
        assert_eq!(
            immediate
                .paint
                .indexed_draw_list(&iced_state.paint, bounds, iced_state.index.visual(),),
            masonry.draw_list(bounds)
        );

        let second = bounds.w * 3.0 / 4.0;
        let iced_second = iced::Point::new(second, 20.0);
        let _ = immediate.on_input(
            &mut iced_state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            iced_bounds,
            Cursor::Available(iced_second),
        );
        let _ = masonry.input(input(PointerPhase::Down, second), &hit(second));
        assert_eq!(
            immediate
                .paint
                .indexed_draw_list(&iced_state.paint, bounds, iced_state.index.visual(),),
            masonry.draw_list(bounds)
        );

        let _ = immediate.on_input(
            &mut iced_state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: iced_first,
            }),
            iced_bounds,
            Cursor::Available(iced_first),
        );
        let _ = masonry.input(input(PointerPhase::Move, first), &hit(first));
        assert_eq!(
            immediate
                .paint
                .indexed_draw_list(&iced_state.paint, bounds, iced_state.index.visual(),),
            masonry.draw_list(bounds)
        );

        let _ = immediate.on_input(
            &mut iced_state,
            &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            iced_bounds,
            Cursor::Available(iced_first),
        );
        let _ = masonry.input(input(PointerPhase::Up, first), &hit(first));
        assert_eq!(
            immediate
                .paint
                .indexed_draw_list(&iced_state.paint, bounds, iced_state.index.visual(),),
            masonry.draw_list(bounds)
        );
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_vertical_vu() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 96.0,
            w: 38.0,
            x: 0.0,
            y: 0.0,
        };
        for ticks in [false, true] {
            assert_idle_parity("", bounds, || {
                (VerticalVu::new(ticks, skin), consts::LEVELS)
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_switch() {
        let skin = builtin::skin();
        for (name, painter, bounds) in [
            (
                "toggle",
                Binary::toggle as fn(&Skin) -> Binary,
                Rect {
                    h: 14.0,
                    w: 26.0,
                    x: 0.0,
                    y: 0.0,
                },
            ),
            (
                "checkbox",
                Binary::checkbox as fn(&Skin) -> Binary,
                Rect {
                    h: 14.0,
                    w: 14.0,
                    x: 0.0,
                    y: 0.0,
                },
            ),
        ] {
            for active in [false, true] {
                assert_idle_parity(
                    &format!("the two hosts must record the same {name}"),
                    bounds,
                    || (painter(skin), active),
                );
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_meter() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 10.0,
            w: 100.0,
            x: 0.0,
            y: 0.0,
        };
        for level in [0.0, 0.5, 1.0] {
            assert_idle_parity("", bounds, || (Meter::new(skin), level));
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_cell() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 36.0,
            w: 40.0,
            x: 0.0,
            y: 0.0,
        };
        for label in [None, Some("A1".to_owned())] {
            for highlighted in [false, true] {
                assert_idle_parity("", bounds, || {
                    (
                        Cell::new(skin),
                        CellData {
                            highlighted,
                            label: label.clone(),
                        },
                    )
                });
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_swatch() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 78.0,
            w: 120.0,
            x: 0.0,
            y: 0.0,
        };
        for role in [ColorRole::Accent, ColorRole::BgInset] {
            assert_idle_parity("", bounds, || {
                (Swatch::new(role, skin), "ACCENT".to_owned())
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_status_dot() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 18.0,
            w: 64.0,
            x: 0.0,
            y: 0.0,
        };
        for tone in [Tone::Neutral, Tone::Accent, Tone::Success, Tone::Danger] {
            assert_idle_parity("", bounds, || {
                (
                    StatusDot::with_active_tone(tone, None, None, skin),
                    StatusDotData {
                        active: false,
                        label: "LIVE".to_owned(),
                    },
                )
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_nav_item() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 30.0,
            w: 198.0,
            x: 0.0,
            y: 0.0,
        };
        for icon in [IconName::Play, IconName::Zvuk] {
            let mark = icon
                .mark()
                .unwrap_or_else(|| panic!("{icon:?} must have a mark"));
            for active in [false, true] {
                let iced = assert_idle_parity("", bounds, || {
                    (
                        NavItem::new(skin, None),
                        NavData {
                            active,
                            mark,
                            label: "BUTTONS".to_owned(),
                        },
                    )
                });
                assert!(
                    iced.commands().len() >= 4,
                    "{icon:?} must draw its icon alongside the rest"
                );
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_button() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 30.0,
            w: 72.0,
            x: 0.0,
            y: 0.0,
        };
        for (style, icon) in [
            (ButtonStyle::Default, None),
            (ButtonStyle::Default, Some(IconName::Play)),
            (ButtonStyle::Transport, None),
            (ButtonStyle::TransportPrimary, None),
            (ButtonStyle::MicroPrimary, Some(IconName::Play)),
            (ButtonStyle::VisNav, None),
        ] {
            for active in [false, true] {
                assert_idle_parity(
                    &format!("the two hosts must record the same {style:?} button"),
                    bounds,
                    || {
                        (
                            Button::new(
                                ButtonConfig::builder()
                                    .maybe_mark(icon.and_then(IconName::mark))
                                    .style(style)
                                    .build(),
                                icon.and_then(IconName::mark),
                                skin,
                            ),
                            ButtonData {
                                active,
                                label: ButtonLabel {
                                    active: Some("PAUSE".to_owned()),
                                    label: "PLAY".to_owned(),
                                },
                            },
                        )
                    },
                );
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_tab() {
        let skin = builtin::skin();
        for (side, w, h) in [
            (TabSide::Top, 94.0, skin.tab_large.height),
            (TabSide::Left, skin.tab_large.rail.width, 41.0),
        ] {
            let bounds = Rect {
                h,
                w,
                x: 0.0,
                y: 0.0,
            };
            for active in [false, true] {
                assert_idle_parity("", bounds, || {
                    (
                        TabLarge::new(side, skin),
                        Labelled {
                            active,
                            label: "MASTER".to_owned(),
                        },
                    )
                });
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_glyph() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 24.0,
            w: 24.0,
            x: 0.0,
            y: 0.0,
        };
        for icon in [IconName::Play, IconName::Zvuk] {
            let mark = icon
                .mark()
                .unwrap_or_else(|| panic!("{icon:?} must have a mark"));
            for color in [skin.rgba(ColorRole::Text), skin.rgba(ColorRole::Accent)] {
                assert_idle_parity("", bounds, || (Glyph::new(14.0), GlyphData { mark, color }));
            }
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_fader() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 34.0,
            w: 200.0,
            x: 0.0,
            y: 0.0,
        };
        for (style, label) in [
            (FaderStyle::Default, None),
            (FaderStyle::Default, Some("VOL".to_owned())),
            (FaderStyle::Volume, None),
        ] {
            let message = format!(
                "the two hosts must record the same {style:?} fader with caption {label:?}"
            );
            assert_idle_parity(&message, bounds, || {
                (
                    Fader::new(style, skin),
                    Captioned {
                        label: label.clone(),
                        value: Some(0.5),
                    },
                )
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_crossfader() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 64.0,
            w: 220.0,
            x: 0.0,
            y: 0.0,
        };
        for ticks in [false, true] {
            assert_idle_parity("", bounds, || {
                (
                    Crossfader::new(ticks, None, None, skin),
                    Drawn {
                        value: 0.8,
                        left: None,
                        right: None,
                    },
                )
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_knob() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 39.0,
            w: 28.0,
            x: 0.0,
            y: 0.0,
        };
        for (style, origin, disabled, label) in [
            (KnobStyle::Default, KnobOrigin::Center, false, None),
            (KnobStyle::Default, KnobOrigin::Center, false, Some("GAIN")),
            (KnobStyle::Small, KnobOrigin::Start, false, None),
            (KnobStyle::Small, KnobOrigin::Center, true, None),
        ] {
            assert_idle_parity("", bounds, || {
                (
                    Knob::new(style, origin, skin),
                    KnobData {
                        disabled,
                        label: label.map(str::to_owned),
                        value: Some(0.25),
                    },
                )
            });
        }
    }

    #[kithara::test]
    fn iced_and_masonry_record_the_same_stereo_meter() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 24.0,
            w: 120.0,
            x: 0.0,
            y: 0.0,
        };
        assert_idle_parity("", bounds, || (StereoMeter::new(skin), consts::LEVELS));
    }
}

#[cfg(test)]
mod indexed {
    use iced::{Point, event::Status, mouse};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{
            bar::preset::{Preset, PresetData},
            design::segmented::{Segmented, SegmentedData},
        },
        builtin,
        hosts::controls::Draws,
        interact::{PointerOwnership, PointerPhase},
        mount,
        render::{ControlAction, ReadValue, Reads, document::probe},
    };

    #[derive(Clone, Copy)]
    struct Points {
        first: Point,
        gap: Point,
        second: Point,
        x_padding: Point,
        y_padding: Point,
    }

    fn bounds() -> Rectangle {
        Rectangle {
            height: 42.0,
            width: 126.0,
            x: 0.0,
            y: 0.0,
        }
    }

    fn preset_data() -> PresetData {
        struct NoReads;

        impl Reads for NoReads {
            fn get(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
                None
            }
        }

        mount::Preset::snapshot(probe(&NoReads))
    }

    fn skin() -> Skin {
        let mut skin = builtin::skin().clone();
        skin.global_bar.selector_padding_y = 4.0;
        skin
    }

    fn points(skin: &Skin) -> Points {
        let metrics = skin.global_bar;
        let selector_x = metrics.selector_padding_x;
        let selector_y = metrics.selector_padding_y;
        let selector_width = bounds().width - selector_x * 2.0;
        let chip_width = (selector_width - metrics.chip_gap) / 2.0;
        let y = selector_y + (bounds().height - selector_y * 2.0) / 2.0;
        Points {
            first: Point::new(selector_x + chip_width / 2.0, y),
            gap: Point::new(selector_x + chip_width + metrics.chip_gap / 2.0, y),
            second: Point::new(
                selector_x + chip_width + metrics.chip_gap + chip_width / 2.0,
                y,
            ),
            x_padding: Point::new(selector_x / 2.0, y),
            y_padding: Point::new(selector_x + chip_width / 2.0, selector_y / 2.0),
        }
    }

    fn preset(skin: &Skin, map: Option<IndexEvent<PresetData>>) -> Gesture<'_, Preset> {
        Gesture::index(
            "bar/presets",
            Paint::pooled(
                Preset::new(skin),
                preset_data(),
                skin,
                &DrawBuffers::default(),
            ),
            2,
            map,
        )
    }

    fn event<Painter>(
        gesture: &Gesture<'_, Painter>,
        state: &mut GestureState<Painter>,
        event: &Event,
        point: Option<Point>,
    ) -> (Option<Published>, Status)
    where
        Painter: PainterLength + 'static,
        Painter::Data: 'static,
    {
        gesture
            .on_input(
                state,
                event,
                bounds(),
                point.map_or(Cursor::Unavailable, Cursor::Available),
            )
            .map_or((None, Status::Ignored), |action| {
                let (event, _, status) = action.into_inner();
                (event, status)
            })
    }

    #[kithara::test]
    fn an_ordinary_indexed_control_keeps_its_path_addressed_select_index() {
        let skin = builtin::skin();
        let gesture = Gesture::index(
            "gallery/segments",
            Paint::pooled(
                Segmented::new(skin),
                SegmentedData {
                    active: None,
                    items: vec!["A".to_owned(), "B".to_owned()],
                },
                skin,
                &DrawBuffers::default(),
            ),
            2,
            None,
        );

        assert_eq!(
            event(
                &gesture,
                &mut GestureState::default(),
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Some(Point::new(94.0, 21.0)),
            ),
            (
                Some(Published::Gesture {
                    path: "gallery/segments".to_owned(),
                    action: ControlAction::SelectIndex(1),
                }),
                Status::Captured,
            )
        );
    }

    #[kithara::test]
    fn preset_mapper_arms_on_down_and_publishes_only_on_same_chip_up() {
        let control = mount::Preset;
        let map = control.index_event();
        let skin = skin();
        let points = points(&skin);

        for (point, expected) in [
            (points.first, builtin::MICRO_PRESET),
            (points.second, builtin::PLAYER_PRESET),
        ] {
            let gesture = preset(&skin, map);
            let mut state = GestureState::default();
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Some(point),
                ),
                (None, Status::Captured),
            );
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Some(point),
                ),
                (
                    Some(Published::Gesture {
                        path: "bar/presets".to_owned(),
                        action: ControlAction::Text(expected.to_owned()),
                    }),
                    Status::Captured,
                )
            );
        }
    }

    #[kithara::test]
    fn preset_mapper_cancels_on_another_chip_cancel_or_leave() {
        let map = mount::Preset.index_event();
        let skin = skin();
        let points = points(&skin);
        let gesture = preset(&skin, map);
        let mut state = GestureState::default();

        let _ = event(
            &gesture,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Some(points.first),
        );
        let _ = event(
            &gesture,
            &mut state,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: points.second,
            }),
            Some(points.second),
        );
        assert_eq!(state.index.visual().pressed_origin, Some(0));
        assert_eq!(state.index.visual().hovered, Some(1));
        assert_eq!(
            event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                Some(points.second),
            )
            .0,
            None
        );

        let _ = event(
            &gesture,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Some(points.first),
        );
        let cancel = Input::Pointer(crate::interact::mouse(PointerPhase::Cancel, None));
        let hit = Hit::new(None, bounds().into());
        let (_, cancelled) = gesture.indexed_input(&mut state, cancel, &hit, 2, map);
        assert!(!cancelled.is_captured());
        assert_eq!(cancelled.ownership(), PointerOwnership::Release);
        assert_eq!(cancelled.value(), None);
        assert_eq!(state.index.visual().pressed_origin, None);

        let _ = event(
            &gesture,
            &mut state,
            &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Some(points.first),
        );
        assert_eq!(
            event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::CursorLeft),
                None,
            ),
            (None, Status::Captured)
        );
        assert_eq!(state.index.visual().pressed_origin, None);
    }

    #[kithara::test]
    fn preset_padding_and_the_outside_are_not_interactive() {
        let map = mount::Preset.index_event();
        let skin = skin();
        let gesture = preset(&skin, map);
        let points = points(&skin);
        for point in [points.first, points.second] {
            let hit = Hit::new(Some(point.into()), bounds().into());
            assert_eq!(gesture.indexed_cursor(&hit, 2), CursorShape::Pointer);
        }

        for point in [
            points.x_padding,
            points.y_padding,
            Point::new(-1.0, points.first.y),
        ] {
            let hit = Hit::new(Some(point.into()), bounds().into());
            assert_eq!(gesture.indexed_cursor(&hit, 2), CursorShape::None);
            let mut state = GestureState::default();
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Some(point),
                ),
                (None, Status::Ignored),
            );
            assert_eq!(state.index.visual().hovered, None);
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Some(point),
                ),
                (None, Status::Ignored),
            );
            assert_eq!(state.index.visual().pressed_origin, None);
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Some(point),
                ),
                (None, Status::Ignored),
            );

            let _ = event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Some(points.first),
            );
            let _ = event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Some(point),
            );
            assert_eq!(state.index.visual().hovered, None);
            assert_eq!(
                event(
                    &gesture,
                    &mut state,
                    &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    Some(point),
                ),
                (None, Status::Captured),
            );
        }
    }

    #[kithara::test]
    fn the_seam_between_two_preset_chips_is_a_target() {
        let skin = skin();
        let gesture = preset(&skin, mount::Preset.index_event());
        let hit = Hit::new(Some(points(&skin).gap.into()), bounds().into());

        assert_eq!(gesture.indexed_cursor(&hit, 2), CursorShape::Pointer);
    }

    fn no_event(_data: &PresetData, _index: usize) -> Option<ControlAction> {
        None
    }

    fn bounded_segment_event(data: &SegmentedData, index: usize) -> Option<ControlAction> {
        data.items
            .get(index)
            .map(|_| ControlAction::Text(index.to_string()))
    }

    #[kithara::test]
    fn invalid_and_out_of_range_mapper_results_publish_nothing() {
        let skin = skin();
        let points = points(&skin);
        let gesture = preset(&skin, Some(no_event));
        let mut state = GestureState::default();
        assert_eq!(
            event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Some(points.first),
            ),
            (None, Status::Captured)
        );
        assert_eq!(
            event(
                &gesture,
                &mut state,
                &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                Some(points.first),
            ),
            (None, Status::Captured)
        );
        assert_eq!(state.index.visual().pressed_origin, None);

        let skin = builtin::skin();
        let out_of_range = Gesture::index(
            "gallery/segments",
            Paint::pooled(
                Segmented::new(skin),
                SegmentedData {
                    active: None,
                    items: vec!["A".to_owned(), "B".to_owned()],
                },
                skin,
                &DrawBuffers::default(),
            ),
            3,
            Some(bounded_segment_event),
        );
        let mut state = GestureState::default();
        for event_kind in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            assert_eq!(
                event(
                    &out_of_range,
                    &mut state,
                    &Event::Mouse(event_kind),
                    Some(Point::new(105.0, 21.0)),
                ),
                (None, Status::Captured)
            );
        }
        assert_eq!(state.index.visual().pressed_origin, None);
    }
}

#[cfg(test)]
mod pressed {
    use iced::{Point, event::Status, mouse, window::RedrawRequest};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{
            button::{Button, ButtonConfig, ButtonLabel},
            nav_item::NavItem,
            painter::{ButtonData, NavData},
        },
        builtin,
        module::{ButtonStyle, IconName},
        render::ControlAction,
    };

    #[kithara::test]
    fn a_press_inside_the_bounds_publishes_an_activation() {
        let skin = builtin::skin();
        let mark = IconName::Play
            .mark()
            .expect("the play icon must have a mark");
        let paint = Paint::pooled(
            NavItem::new(skin, None),
            NavData {
                mark,
                active: false,
                label: "BUTTONS".to_owned(),
            },
            skin,
            &DrawBuffers::default(),
        );
        let gesture = Gesture::press("gallery/buttons/item", paint);
        let bounds = Rectangle {
            height: 30.0,
            width: 198.0,
            x: 0.0,
            y: 0.0,
        };
        let cursor = Cursor::Available(Point::new(99.0, 15.0));
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let mut state = GestureState::default();

        let action = gesture
            .on_input(&mut state, &press, bounds, cursor)
            .expect("a press inside the bounds must publish");

        assert_eq!(
            action.into_inner(),
            (
                Some(Published::Gesture {
                    path: "gallery/buttons/item".to_owned(),
                    action: ControlAction::Activate,
                }),
                RedrawRequest::Wait,
                Status::Captured,
            )
        );
    }

    #[kithara::test]
    fn releasing_a_pressed_button_repaints_without_publishing() {
        let skin = builtin::skin();
        let gesture = Gesture::press("transport/play", button_paint(skin, false));
        let bounds = Rectangle {
            height: 28.0,
            width: 48.0,
            x: 0.0,
            y: 0.0,
        };
        let cursor = Cursor::Available(Point::new(24.0, 14.0));
        let mut state = GestureState::default();

        let pressed = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let _ = gesture.on_input(&mut state, &pressed, bounds, cursor);
        assert!(state.press.is_pressed(), "a press inside the bounds holds");

        let released = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
        let action = gesture
            .on_input(&mut state, &released, bounds, cursor)
            .expect("letting go of a pressed button must repaint it");

        assert!(!state.press.is_pressed());
        assert_eq!(action.into_inner().0, None);
    }

    #[kithara::test]
    fn a_button_draws_a_different_list_while_it_is_pressed() {
        let skin = builtin::skin();
        let paint = button_paint(skin, false);
        let bounds = Rect {
            h: 28.0,
            w: 48.0,
            x: 0.0,
            y: 0.0,
        };
        let state = PaintState::default();

        assert_ne!(
            paint.draw_list(&state, bounds, VisualState::Idle),
            paint.draw_list(&state, bounds, VisualState::Pressed)
        );
    }

    #[kithara::test]
    fn a_painter_that_ignores_the_pointer_says_so() {
        assert!(Button::READS_POINTER);
        assert!(!NavItem::READS_POINTER);
    }

    fn button_paint(skin: &Skin, active: bool) -> Paint<'_, Button> {
        Paint::pooled(
            Button::new(
                ButtonConfig::builder()
                    .style(ButtonStyle::TransportPrimary)
                    .build(),
                None,
                skin,
            ),
            ButtonData {
                active,
                label: ButtonLabel {
                    active: Some("PAUSE".to_owned()),
                    label: "PLAY".to_owned(),
                },
            },
            skin,
            &DrawBuffers::default(),
        )
    }
}

#[cfg(test)]
mod dragged {
    use iced::{Point, mouse};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{design::crossfader::Drawn, painter::Captioned},
        builtin,
        hosts::controls::{Draws, Grip},
        module::FaderStyle,
        mount,
        render::ControlAction,
    };

    #[kithara::test]
    fn a_fader_press_seeks_to_the_fraction_of_the_rail_it_landed_on() {
        let step = builtin::skin().fader.step;

        for fraction in [0.0_f32, 0.25, 0.5, 0.75] {
            let value = fader_press(fraction);

            assert!(
                (value - f64::from(fraction)).abs() <= step,
                "a press at {fraction} of the rail set {value}"
            );
        }
    }

    #[kithara::test]
    fn a_fader_publishes_a_multiple_of_the_step_its_skin_names() {
        let step = builtin::skin().fader.step;
        let steps = fader_press(1.0 / 3.0) / step;

        assert!(
            (steps - steps.round()).abs() < 1e-9,
            "a fader must publish a multiple of {step}, and {steps} steps is not one"
        );
    }

    fn fader_press(fraction: f32) -> f64 {
        let skin = builtin::skin();
        let control = mount::scalar::fader::host::Fader::builder()
            .style(FaderStyle::Default)
            .build();
        let data = || Captioned {
            label: Some("VOL".to_owned()),
            value: Some(0.5),
        };
        let Grip::Drag(drag) = control.grip(skin, &data()) else {
            panic!("a fader must grip a drag");
        };
        let bounds = Rectangle {
            height: 34.0,
            width: 200.0,
            x: 0.0,
            y: 0.0,
        };
        let rail = control.painter(skin).rail(bounds.into(), true);
        let gesture = Gesture::drag(
            "mixer/vol",
            Paint::pooled(control.painter(skin), data(), skin, &DrawBuffers::default()),
            drag,
        );
        let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
        let cursor = Cursor::Available(Point::new(
            rail.x + rail.w * fraction,
            rail.y + rail.h / 2.0,
        ));
        let action = gesture
            .on_input(&mut GestureState::default(), &press, bounds, cursor)
            .unwrap_or_else(|| panic!("a press at {fraction} of the rail must publish"));
        let Some(Published::Gesture {
            action: ControlAction::SetScalar(value),
            ..
        }) = action.into_inner().0
        else {
            panic!("a press at {fraction} of the rail must set a scalar");
        };
        value
    }

    #[kithara::test]
    fn an_absolute_drag_seeks_to_the_fraction_under_the_pointer() {
        let skin = builtin::skin();
        let control = mount::scalar::crossfader::host::Crossfader::builder()
            .ticks(false)
            .build();
        let value = Drawn {
            value: 0.8,
            left: None,
            right: None,
        };
        let Grip::Drag(drag) = control.grip(skin, &value) else {
            panic!("a crossfader must grip a drag");
        };
        let gesture = Gesture::drag(
            "mixer/xfade",
            Paint::pooled(control.painter(skin), value, skin, &DrawBuffers::default()),
            drag,
        );
        let bounds = Rectangle {
            height: 40.0,
            width: 200.0,
            x: 0.0,
            y: 0.0,
        };
        let mut state = GestureState::default();

        for (x, event, value) in [
            (50.0, mouse::Event::ButtonPressed(mouse::Button::Left), 0.25),
            (
                150.0,
                mouse::Event::CursorMoved {
                    position: Point::new(150.0, 20.0),
                },
                0.75,
            ),
        ] {
            let cursor = Cursor::Available(Point::new(x, 20.0));
            let action = gesture
                .on_input(&mut state, &Event::Mouse(event), bounds, cursor)
                .expect("a press and a move under it must seek");

            assert_eq!(
                action.into_inner().0,
                Some(Published::Gesture {
                    path: "mixer/xfade".to_owned(),
                    action: ControlAction::SetScalar(value),
                })
            );
        }
    }
}

#[cfg(test)]
mod lengths {
    use iced::advanced::{layout::Limits, widget::Tree};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{
            button::{Button, ButtonConfig, ButtonLabel},
            label::Telemetry,
            painter::{ButtonData, Labelled},
            tab::TabLarge,
        },
        builtin,
        iced::testing::headless_renderer,
        module::{ButtonStyle, ScalarFormat, TabSide},
    };

    fn paint(style: ButtonStyle, skin: &Skin) -> Paint<'_, Button> {
        Paint::pooled(
            Button::new(ButtonConfig::builder().style(style).build(), None, skin),
            ButtonData {
                active: false,
                label: ButtonLabel {
                    active: None,
                    label: "PLAY".to_owned(),
                },
            },
            skin,
            &DrawBuffers::default(),
        )
    }

    #[kithara::test]
    fn a_transport_button_keeps_its_share_of_the_row() {
        let skin = builtin::skin();

        assert_eq!(
            paint(ButtonStyle::Transport, skin).length().0,
            Length::FillPortion(skin.button.transport_portion)
        );
        assert_eq!(
            paint(ButtonStyle::TransportPrimary, skin).length().0,
            Length::FillPortion(skin.button.primary_portion)
        );
    }

    #[kithara::test]
    fn a_fixed_button_takes_the_width_its_skin_names() {
        let skin = builtin::skin();

        assert_eq!(
            paint(ButtonStyle::MicroPrimary, skin).length().0,
            Length::Fixed(skin.button.micro_size)
        );
        assert_eq!(
            paint(ButtonStyle::VisNav, skin).length().0,
            Length::Fixed(skin.vis.nav_cell_size)
        );
    }

    #[kithara::test]
    fn a_default_button_fills_the_box_it_is_given() {
        assert_eq!(
            paint(ButtonStyle::Default, builtin::skin()).length().0,
            Length::Fill
        );
    }

    #[kithara::test]
    fn bare_scalar_fills_only_an_assigned_width() {
        const COLUMN_WIDTH: f32 = 96.0;
        const ROW_HEIGHT: f32 = 36.0;
        const SHORT_VALUE: f64 = 10.0;
        const LONG_VALUE: f64 = 250.0;

        let skin = builtin::skin();
        let renderer = headless_renderer();
        let limits = Limits::new(IcedSize::ZERO, IcedSize::new(COLUMN_WIDTH, ROW_HEIGHT));
        let width = |value, stretch| {
            let mut element = Paint::pooled(
                Telemetry::new(ScalarFormat::Default, false, skin),
                value,
                skin,
                &DrawBuffers::default(),
            )
            .stretch(stretch)
            .view();
            let mut tree = Tree::new(element.as_widget());
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits)
                .size()
                .width
        };

        assert!(width(SHORT_VALUE, false) < width(LONG_VALUE, false));
        for value in [SHORT_VALUE, LONG_VALUE] {
            assert_eq!(width(value, true), COLUMN_WIDTH);
        }
    }

    #[kithara::test]
    fn a_tab_is_as_wide_as_its_word() {
        let skin = builtin::skin();
        let renderer = headless_renderer();
        let mut element = Paint::pooled(
            TabLarge::new(TabSide::Top, skin),
            Labelled {
                active: true,
                label: "DECK MICRO".to_owned(),
            },
            skin,
            &DrawBuffers::default(),
        )
        .view();
        let mut tree = Tree::new(element.as_widget());

        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &Limits::new(IcedSize::ZERO, IcedSize::new(320.0, 80.0)),
        );

        assert!(
            (node.size().width - 94.0).abs() < 0.001,
            "iced gave this label and skin 94 px; a {} px tab would move its siblings",
            node.size().width
        );
        assert_eq!(node.size().height, skin.tab_large.height);
    }

    #[cfg(feature = "masonry")]
    mod masonry_host {
        use super::*;
        use crate::{
            atoms::bar::preset::Preset,
            expand::ControlSpec,
            hosts::{
                controls::{Draws, declared_box},
                solve::{Length as Neutral, Size},
            },
            mount,
            size::SizeSpec,
        };

        #[kithara::test]
        fn what_a_parent_is_told_matches_what_the_painter_asks_for() {
            let skin = builtin::skin();
            assert_eq!(
                declared_box(&ControlSpec::SettingsButton, None, skin),
                mount::Settings.painter(skin).length(),
                "the two hosts must weigh a settings button the same"
            );
            assert_eq!(
                declared_box(&ControlSpec::PresetSelector, None, skin),
                Preset::new(skin).declared(),
                "the two hosts must weigh the preset picker the same"
            );
        }

        #[kithara::test]
        fn an_override_answers_over_the_control_owners_box() {
            let skin = builtin::skin();
            let stated = SizeSpec::new(crate::size::Dim::Fixed(100.0), crate::size::Dim::Shrink);

            assert_eq!(
                declared_box(&ControlSpec::SettingsButton, Some(stated), skin),
                Size::new(Neutral::Fixed(100.0), Neutral::Shrink),
                "a stated dimension answers for the axis it names"
            );
        }
    }

    #[kithara::test]
    fn a_painted_canvas_is_sized_from_its_painter() {
        let skin = builtin::skin();
        let element = paint(ButtonStyle::TransportPrimary, skin).view();

        assert_eq!(
            element.as_widget().size(),
            iced::Size::new(
                Length::FillPortion(skin.button.primary_portion),
                Length::Fill
            )
        );
    }

    #[kithara::test]
    fn a_gesturing_canvas_is_sized_from_its_painter() {
        let skin = builtin::skin();
        let element =
            Gesture::press("transport/play", paint(ButtonStyle::TransportPrimary, skin)).view();

        assert_eq!(
            element.as_widget().size(),
            iced::Size::new(
                Length::FillPortion(skin.button.primary_portion),
                Length::Fill
            )
        );
    }
}

#[cfg(test)]
mod cached {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::{design::meter::Meter, toggle::Binary},
        builtin,
    };

    mod consts {
        use super::Rect;

        pub(super) const BOX: Rect = Rect {
            h: 40.0,
            w: 120.0,
            x: 0.0,
            y: 0.0,
        };
    }

    fn frame<Painter>(
        state: &ControlState<Painter>,
        painter: Painter,
        data: Painter::Data,
        bounds: Rect,
    ) -> Marked
    where
        Painter: PainterLength + 'static,
        Painter::Data: 'static,
    {
        let paint = Paint::pooled(painter, data, builtin::skin(), &DrawBuffers::default());
        state.mark(
            paint.key(bounds, 1.0, Visual::Whole(VisualState::Idle)),
            || paint.draw_list(state, bounds, VisualState::Idle),
        )
    }

    #[kithara::test]
    fn an_unchanged_control_is_not_drawn_again() {
        let skin = builtin::skin();
        let state = PaintState::default();
        frame(&state, Meter::new(skin), 0.5, consts::BOX);

        assert_eq!(
            frame(&state, Meter::new(skin), 0.5, consts::BOX),
            Marked::Kept,
            "an unchanged control must not be drawn from at all"
        );
    }

    #[kithara::test]
    fn a_control_whose_value_moved_draws_again() {
        let skin = builtin::skin();
        let state = PaintState::default();
        frame(&state, Meter::new(skin), 0.5, consts::BOX);

        assert_eq!(
            frame(&state, Meter::new(skin), 0.75, consts::BOX),
            Marked::Changed,
            "a control must not be left showing the value it no longer holds"
        );
    }

    #[kithara::test]
    fn a_control_that_was_resized_draws_again() {
        let skin = builtin::skin();
        let state = PaintState::default();
        let wider = Rect {
            w: consts::BOX.w + 1.0,
            ..consts::BOX
        };
        frame(&state, Meter::new(skin), 0.5, consts::BOX);

        assert_eq!(frame(&state, Meter::new(skin), 0.5, wider), Marked::Changed);
    }

    #[kithara::test]
    fn a_control_replaced_by_another_does_not_keep_its_picture() {
        let skin = builtin::skin();
        let state = PaintState::default();
        frame(&state, Binary::toggle(skin), false, consts::BOX);

        assert_eq!(
            frame(&state, Binary::checkbox(skin), false, consts::BOX),
            Marked::Changed,
            "a checkbox must not be left showing a switch"
        );
    }
}

#[cfg(test)]
pub(super) mod picture_tests {
    pub(crate) use consts::WORDS;
    use iced::{Font, Pixels, Rectangle, Renderer, Size};
    use iced_tiny_skia::{Layer, Primitive};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        ids::SourceUri,
        shaping::{FontId, FontPolicy, GlyphFace},
        skin::{TextRoleSkin, parse_skin_over},
    };

    mod consts {
        pub(crate) const WORDS: &str = "WWWWiiii";
    }

    pub(crate) fn skin(font: FontId) -> Skin {
        let origin = SourceUri("theme/skin.ron".into());
        let document = parse_skin_over(
            builtin::skin_doc(),
            r#"(schema: "kithara.skin", version: 1, id: "owned-font",
                fonts: {Sans: ["face.ttf"], Mono: ["face.ttf"], Display: ["face.ttf"]})"#,
            &origin,
        )
        .unwrap();
        let mut resolver = builtin::resolver();
        resolver.insert_bytes("theme/face.ttf", font.bytes());
        Skin::resolve_with_font_policy(
            document,
            builtin::text_doc(),
            &origin,
            &resolver,
            FontPolicy::Embedded,
        )
        .unwrap()
    }

    pub(crate) fn assert_font(skin: &Skin, role: TextRoleSkin, font: FontId) {
        let run = TextContext::from(skin.text_resources.as_ref()).shape(WORDS, role, None);
        assert!(!run.segments().is_empty());
        for segment in run.segments() {
            let GlyphFace::System(data) = segment.face() else {
                panic!("the drawn role must use the explicitly supplied font bytes");
            };
            assert_eq!(data.data.as_ref(), font.bytes());
            assert!(segment.glyphs().iter().all(|glyph| glyph.id != 0));
        }
    }

    pub(crate) fn renderer() -> Renderer {
        Renderer::Secondary(iced_tiny_skia::Renderer::new(Font::DEFAULT, Pixels(14.0)))
    }

    pub(crate) fn reset(renderer: &mut Renderer) {
        renderer.reset(Rectangle::with_size(Size::new(640.0, 480.0)));
    }

    pub(crate) fn layer(renderer: &mut Renderer) -> Layer {
        let Renderer::Secondary(renderer) = renderer else {
            panic!("the structural witness uses TinySkia");
        };
        let layers: Vec<_> = renderer
            .layers()
            .iter()
            .filter(|layer| !layer.primitives.is_empty())
            .collect();
        assert_eq!(layers.len(), 1);
        assert!(
            layers[0]
                .primitives
                .iter()
                .all(|item| !item.as_slice().is_empty())
        );
        (*layers[0]).clone()
    }

    pub(crate) fn primitives(layer: &Layer) -> Vec<&Primitive> {
        layer
            .primitives
            .iter()
            .flat_map(|item| item.as_slice().iter())
            .collect()
    }

    pub(crate) fn assert_picture(actual: &Layer, fresh: &Layer) {
        assert_eq!(actual.bounds, fresh.bounds);
        assert!(actual.quads.is_empty() && fresh.quads.is_empty());
        assert!(actual.images.is_empty() && fresh.images.is_empty());
        assert!(actual.text.iter().all(|item| item.as_slice().is_empty()));
        assert!(fresh.text.iter().all(|item| item.as_slice().is_empty()));
        assert_eq!(actual.primitives.len(), fresh.primitives.len());
        assert!(!actual.primitives.is_empty());
        for (actual, fresh) in actual.primitives.iter().zip(&fresh.primitives) {
            assert_eq!(actual.as_slice(), fresh.as_slice());
            assert_eq!(actual.transformation(), fresh.transformation());
            assert_eq!(actual.clip_bounds(), fresh.clip_bounds());
        }
    }

    pub(crate) fn assert_reused(first: &Layer, next: &Layer) {
        assert_eq!(first.primitives.len(), next.primitives.len());
        assert!(!first.primitives.is_empty());
        for (first, next) in first.primitives.iter().zip(&next.primitives) {
            assert!(!first.as_slice().is_empty());
            assert_eq!(first.as_slice().as_ptr(), next.as_slice().as_ptr());
        }
    }

    pub(crate) fn assert_changed(first: &Layer, next: &Layer) {
        assert!(!first.primitives.is_empty() && !next.primitives.is_empty());
        assert_ne!(
            first.primitives[0].as_slice().as_ptr(),
            next.primitives[0].as_slice().as_ptr(),
        );
        assert_ne!(primitives(first), primitives(next));
    }

    #[kithara::test]
    fn retained_shaping_reconciles_equal_maps_with_distinct_resource_owners() {
        let first = skin(FontId::InterRegular);
        let second = skin(FontId::InterRegular);
        assert_eq!(first.text_resources, second.text_resources);
        assert!(!Arc::ptr_eq(&first.text_resources, &second.text_resources));
        let kept = RefCell::default();
        let before = shaped_with_resources(&kept, &first.text_resources, |text| {
            text.shape(WORDS, first.chrome.chip_text, None)
        });
        let after = shaped_with_resources(&kept, &second.text_resources, |text| {
            text.shape(WORDS, second.chrome.chip_text, None)
        });
        let fresh = TextContext::from(second.text_resources.as_ref()).shape(
            WORDS,
            second.chrome.chip_text,
            None,
        );
        let fresh_first = TextContext::from(first.text_resources.as_ref()).shape(
            WORDS,
            first.chrome.chip_text,
            None,
        );
        assert_eq!(before, fresh_first);
        assert_eq!(after, fresh);
        let current = kept.borrow();
        assert!(Arc::ptr_eq(
            &current.as_ref().unwrap().0,
            &second.text_resources
        ));
    }
}
