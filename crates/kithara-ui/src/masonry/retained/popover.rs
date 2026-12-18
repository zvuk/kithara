use std::{cell::Cell, rc::Rc};

use masonry::{
    accesskit::{Node as AccessNode, Role},
    core::{
        AccessCtx, BoxConstraints, ChildrenIds, ComposeCtx, EventCtx, LayoutCtx, NewWidget,
        PaintCtx, PointerEvent, PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, Widget,
        WidgetId, WidgetPod, WidgetRef, find_widget_under_pointer,
    },
    kurbo::{Point, Rect as MasonryRect, Size as MasonrySize, Vec2},
    vello::Scene,
};
use num_traits::cast::AsPrimitive;
use tracing::{Span, trace_span};

use super::{custom::HostAction, flex::box_constraints, node::Node};
use crate::{
    backends::VelloBackend,
    draw::{DrawListBuilder, Rect, Rgba, replay},
    hosts::{
        layer::place_popover,
        solve::{self, Limits, Size},
    },
    masonry::widgets::{draw_rect, surface_layer_widget},
    module::{PopoverAlign, PopoverAt},
    render::Skin,
};

/// What a surface is, which decides the room it takes from what is under it.
pub(crate) enum SurfaceKind {
    /// Hangs on its anchor and takes only its own surface. It opens at the
    /// press that opened it, so it keeps the press it last saw and the one it
    /// opened at.
    Popover {
        pointer: Cell<Option<Point>>,
        press: Cell<Option<Point>>,
    },
    /// Takes the whole window and the keyboard.
    Modal,
}

impl SurfaceKind {
    pub(crate) const fn popover() -> Self {
        Self::Popover {
            pointer: Cell::new(None),
            press: Cell::new(None),
        }
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct PopoverState {
    #[field(get, vis = "pub(crate)")]
    kind: SurfaceKind,
    anchor: Cell<Option<MasonryRect>>,
    open: Cell<bool>,
    surface: Cell<MasonryRect>,
}

impl PopoverState {
    pub(crate) const fn new(kind: SurfaceKind) -> Self {
        Self {
            kind,
            anchor: Cell::new(None),
            open: Cell::new(false),
            surface: Cell::new(MasonryRect::ZERO),
        }
    }

    pub(crate) fn bank(&self, point: Point) {
        if let SurfaceKind::Popover { press, .. } = &self.kind {
            press.set(Some(point));
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open.get()
    }

    pub(crate) fn latch(&self, open: bool) {
        let was_open = self.open.replace(open);
        if open
            && !was_open
            && let SurfaceKind::Popover { pointer, press } = &self.kind
        {
            pointer.set(press.take());
        }
    }

    /// The press the surface opened at.
    fn pointer(&self) -> Option<Point> {
        match &self.kind {
            SurfaceKind::Popover { pointer, .. } => pointer.get(),
            SurfaceKind::Modal => None,
        }
    }

    /// Takes up where the node this surface hangs on stands, or nothing when
    /// it stands nowhere.
    pub(crate) fn set_anchor(&self, anchor: Option<MasonryRect>) {
        self.anchor.set(anchor);
    }

    /// The box this surface hangs on while it stands, and nothing when it does
    /// not stand at all.
    ///
    /// A surface stands when the document holds it open *and* the node it opens
    /// from is itself in the picture. One document can mount the same menu on
    /// two anchors and show whichever one the room reaches, and both read the
    /// one flag: a surface hanging on the anchor that stands aside has no box
    /// to hang on, and one that opened anyway would take the window origin and
    /// cover the room the standing anchor is using.
    pub(crate) fn standing(&self) -> Option<MasonryRect> {
        self.open.get().then(|| self.anchor.get()).flatten()
    }

    delegate::delegate! {
        to self.surface {
            #[call(get)]
            pub(crate) fn surface(&self) -> MasonryRect;
            #[call(set)]
            pub(crate) fn stand(&self, surface: MasonryRect);
        }
    }
}

pub(crate) struct PopoverLayer {
    surface_size: MasonrySize,
    align: PopoverAlign,
    at: PopoverAt,
    state: Rc<PopoverState>,
    background: Rgba,
    border: Rgba,
    cap: Rgba,
    declared: Size<solve::Length>,
    child: WidgetPod<Node>,
    border_radius: f32,
    border_width: f32,
    cap_height: f32,
}

impl PopoverLayer {
    pub(crate) fn new(
        content: NewWidget<Node>,
        declared: Size<solve::Length>,
        state: Rc<PopoverState>,
        at: PopoverAt,
        align: PopoverAlign,
        skin: &Skin,
    ) -> Self {
        let frame = skin.pop.frame;
        Self {
            align,
            at,
            declared,
            state,
            background: skin.rgba(skin.pop.background),
            border: skin.rgba(frame.border),
            border_radius: frame.radius,
            border_width: frame.border_width,
            cap: skin.rgba(skin.pop.cap_color),
            cap_height: skin.pop.cap_height,
            child: content.to_pod(),
            surface_size: MasonrySize::ZERO,
        }
    }
}

impl Widget for PopoverLayer {
    type Action = HostAction;

    fn compose(&mut self, ctx: &mut ComposeCtx<'_>) {
        let Some(anchor) = self.state.standing() else {
            self.state.stand(MasonryRect::ZERO);
            return;
        };
        let position = place(
            anchor,
            (self.at == PopoverAt::Pointer)
                .then(|| self.state.pointer())
                .flatten(),
            self.surface_size,
            ctx.size(),
            self.align,
        );
        let surface = MasonryRect::from_origin_size(position, self.surface_size);
        self.state.stand(surface);
        ctx.set_animated_child_scroll_translation(
            &mut self.child,
            Vec2::new(position.x, position.y),
        );
    }

    fn find_widget_under_pointer<'ctx>(
        &'ctx self,
        ctx: QueryCtx<'ctx>,
        pos: Point,
    ) -> Option<WidgetRef<'ctx, dyn Widget>> {
        if !self.state.surface().contains(pos) {
            return None;
        }
        find_widget_under_pointer(self, ctx, pos)
    }

    fn layout(
        &mut self,
        ctx: &mut LayoutCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        constraints: &BoxConstraints,
    ) -> MasonrySize {
        let viewport = constraints.max();
        let standing = self.state.standing().is_some();
        ctx.set_stashed(&mut self.child, !standing);
        if !standing {
            self.surface_size = MasonrySize::ZERO;
            return viewport;
        }
        let frame = f64::from(self.border_width);
        let cap = f64::from(self.cap_height);
        let inner_max = Size::new(
            (viewport.width - frame * 2.0).max(0.0).as_(),
            (viewport.height - frame * 2.0 - cap).max(0.0).as_(),
        );
        let content = fit_content(ctx, &mut self.child, self.declared, inner_max);
        ctx.place_child(&mut self.child, Point::new(frame, frame + cap));
        self.surface_size = MasonrySize::new(
            f64::from(content.width) + frame * 2.0,
            f64::from(content.height) + frame * 2.0 + cap,
        );
        viewport
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaPopoverLayer", id = id.trace())
    }

    fn on_pointer_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        event: &PointerEvent,
    ) {
        if matches!(event, PointerEvent::Down(_)) {
            ctx.set_handled();
        }
    }

    fn paint(&mut self, _ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        if self.state.standing().is_none() {
            return;
        }
        let rect = draw_rect(self.state.surface());
        let mut list = DrawListBuilder::default();
        list.fill_rounded_rect(rect, self.border_radius, self.background);
        list.fill_rect(
            Rect {
                h: self.cap_height,
                w: (rect.w - self.border_width * 2.0).max(0.0),
                x: rect.x + self.border_width,
                y: rect.y + self.border_width,
            },
            self.cap,
        );
        list.stroke_rounded_rect(rect, self.border_radius, self.border, self.border_width);
        replay(&list.finish(), &mut VelloBackend::new(scene));
    }

    surface_layer_widget!();
}

/// Lays a surface's content out within `room`: measured first, then held at
/// the size its declared lengths resolve to, which it returns.
pub(crate) fn fit_content(
    ctx: &mut LayoutCtx<'_>,
    child: &mut WidgetPod<Node>,
    declared: Size<solve::Length>,
    room: Size,
) -> Size {
    let limits = Limits::new(Size::ZERO, room);
    Node::set_child_limits(ctx, child, limits);
    let measured = ctx.run_layout(child, &box_constraints(limits));
    let content = limits.resolve(
        declared.width,
        declared.height,
        Size::new(measured.width.as_(), measured.height.as_()),
    );
    Node::set_child_limits(ctx, child, Limits::new(content, content));
    ctx.run_layout(
        child,
        &BoxConstraints::tight(MasonrySize::new(
            f64::from(content.width),
            f64::from(content.height),
        )),
    );
    content
}

fn place(
    anchor: MasonryRect,
    pointer: Option<Point>,
    surface: MasonrySize,
    viewport: MasonrySize,
    align: PopoverAlign,
) -> Point {
    let point = place_popover(
        draw_rect(anchor),
        pointer.map(|point| crate::draw::Pt {
            x: point.x.as_(),
            y: point.y.as_(),
        }),
        Size::new(surface.width.as_(), surface.height.as_()),
        Size::new(viewport.width.as_(), viewport.height.as_()),
        align,
    );
    Point::new(f64::from(point.x), f64::from(point.y))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn placement_matches_iced_flip_alignment_and_clamp_contract() {
        let anchor = MasonryRect::new(40.0, 30.0, 90.0, 50.0);
        assert_eq!(
            place(
                anchor,
                None,
                MasonrySize::new(100.0, 60.0),
                MasonrySize::new(200.0, 140.0),
                PopoverAlign::Start,
            ),
            Point::new(39.0, 50.0),
        );
        assert_eq!(
            place(
                MasonryRect::new(180.0, 120.0, 195.0, 135.0),
                None,
                MasonrySize::new(100.0, 60.0),
                MasonrySize::new(200.0, 140.0),
                PopoverAlign::End,
            ),
            Point::new(96.0, 60.0),
        );
    }

    #[kithara::test]
    fn every_open_latches_its_own_press_after_a_close() {
        let state = PopoverState::new(SurfaceKind::popover());
        let first = Point::new(12.0, 18.0);
        let second = Point::new(44.0, 52.0);

        state.bank(first);
        state.latch(true);
        assert!(state.is_open());
        assert_eq!(state.pointer(), Some(first));

        state.latch(false);
        assert!(!state.is_open());

        state.bank(second);
        state.latch(true);
        assert!(state.is_open());
        assert_eq!(state.pointer(), Some(second));
    }
}
