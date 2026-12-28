use std::rc::Rc;

use masonry::{
    accesskit::{Node as AccessNode, Role},
    core::{
        AccessCtx, BoxConstraints, ChildrenIds, EventCtx, LayoutCtx, NewWidget, PaintCtx,
        PointerEvent, PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, Widget, WidgetId,
        WidgetPod, WidgetRef, find_widget_under_pointer,
    },
    kurbo::{Affine, Point, Rect as MasonryRect, Size as MasonrySize, Vec2},
    vello::Scene,
};
use num_traits::cast::AsPrimitive;
use tracing::{Span, trace_span};

use super::{
    built::{PopoverRegistration, WindowTracker, Within},
    draw_rect, surface_layer_widget,
};
use crate::{
    backends::{VelloBackend, paint_color},
    draw::{DrawListBuilder, Rect, replay},
    hosts::{
        layer::ModalChrome,
        solve::{self, Size},
    },
    masonry::retained::{
        custom::HostAction,
        node::Node,
        popover::{PopoverState, SurfaceKind, fit_content},
    },
    render::Skin,
};

/// The modal layer: a window-wide scrim with framed content centered
/// on it. It captures every press outside the content.
pub(crate) struct ModalLayer {
    chrome: ModalChrome,
    state: Rc<PopoverState>,
    declared: Size<solve::Length>,
    child: WidgetPod<Node>,
}

impl ModalLayer {
    pub(crate) fn new(
        content: NewWidget<Node>,
        declared: Size<solve::Length>,
        state: Rc<PopoverState>,
        skin: &Skin,
    ) -> Self {
        Self {
            declared,
            state,
            chrome: ModalChrome::new(skin),
            child: content.to_pod(),
        }
    }
}

fn masonry_rect(rect: Rect) -> MasonryRect {
    MasonryRect::new(
        f64::from(rect.x),
        f64::from(rect.y),
        f64::from(rect.x + rect.w),
        f64::from(rect.y + rect.h),
    )
}

impl Widget for ModalLayer {
    type Action = HostAction;

    fn find_widget_under_pointer<'ctx>(
        &'ctx self,
        ctx: QueryCtx<'ctx>,
        pos: Point,
    ) -> Option<WidgetRef<'ctx, dyn Widget>> {
        self.state.standing()?;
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
            self.state.stand(MasonryRect::ZERO);
            return viewport;
        }
        let window = Size::new(viewport.width.as_(), viewport.height.as_());
        let content = fit_content(
            ctx,
            &mut self.child,
            self.declared,
            ModalChrome::room(window),
        );
        let surface = self.chrome.surface(content, window);
        let at = self.chrome.content(surface);
        ctx.place_child(&mut self.child, Point::from(at));
        self.state.stand(masonry_rect(surface));
        viewport
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaModalLayer", id = id.trace())
    }

    fn on_pointer_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        _event: &PointerEvent,
    ) {
        ctx.set_handled();
    }

    /// Draws the scrim over the window, then the shadow and the framed
    /// surface under the content.
    fn paint(&mut self, ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        if self.state.standing().is_none() {
            return;
        }
        let chrome = self.chrome;
        let viewport = ctx.size();
        let mut scrim = DrawListBuilder::default();
        scrim.fill_rect(
            Rect {
                x: 0.0,
                y: 0.0,
                w: viewport.width.as_(),
                h: viewport.height.as_(),
            },
            chrome.scrim,
        );
        replay(&scrim.finish(), &mut VelloBackend::new(scene));
        let surface = self.state.surface();
        let offset = Vec2::new(
            f64::from(chrome.shadow_offset.x),
            f64::from(chrome.shadow_offset.y),
        );
        scene.draw_blurred_rounded_rect(
            Affine::IDENTITY,
            surface + offset,
            paint_color(chrome.shadow),
            f64::from(chrome.radius),
            f64::from(chrome.blur / 2.0),
        );
        let surface = draw_rect(surface);
        let inset = chrome.border_width / 2.0;
        let mut frame = DrawListBuilder::default();
        frame.fill_rounded_rect(surface, chrome.radius, chrome.background);
        frame.stroke_rounded_rect(
            Rect {
                x: surface.x + inset,
                y: surface.y + inset,
                w: surface.w - chrome.border_width,
                h: surface.h - chrome.border_width,
            },
            chrome.radius,
            chrome.border,
            chrome.border_width,
        );
        replay(&frame.finish(), &mut VelloBackend::new(scene));
    }

    /// Draws the corner ticks over the content.
    fn post_paint(
        &mut self,
        _ctx: &mut PaintCtx<'_>,
        _props: &PropertiesRef<'_>,
        scene: &mut Scene,
    ) {
        if self.state.standing().is_none() {
            return;
        }
        let mut ticks = DrawListBuilder::default();
        for tick in self.chrome.ticks(draw_rect(self.state.surface())) {
            ticks.fill_rect(tick, self.chrome.tick);
        }
        replay(&ticks.finish(), &mut VelloBackend::new(scene));
    }

    surface_layer_widget!();
}

/// Stacks every modal above other surfaces and under the window layer,
/// regardless of document order. Layer order controls paint order;
/// surface order controls input routing.
pub(crate) fn stack_modals_on_top(
    layers: &mut [NewWidget<dyn Widget>],
    popovers: &mut [Within<PopoverRegistration>],
    window: Option<&WindowTracker>,
) {
    popovers.sort_by_key(|popover| matches!(popover.item.state.kind(), SurfaceKind::Modal));
    let modals: Vec<WidgetId> = popovers
        .iter()
        .filter(|popover| matches!(popover.item.state.kind(), SurfaceKind::Modal))
        .map(|popover| popover.item.layer)
        .collect();
    let edges = window.and_then(|window| window.layer);
    layers.sort_by_key(|layer| {
        let id = layer.id();
        (Some(id) == edges, modals.contains(&id))
    });
}
