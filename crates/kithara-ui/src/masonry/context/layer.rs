use masonry::{
    accesskit::{Node as AccessNode, Role},
    core::{
        AccessCtx, BoxConstraints, ChildrenIds, EventCtx, LayoutCtx, PaintCtx, PointerEvent,
        PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, Widget, WidgetId, WidgetRef,
    },
    kurbo::{Affine, Point, Size},
    vello::Scene,
};
use tracing::{Span, trace_span};

use super::ContextMenuHost;
use crate::{
    backends::affine,
    masonry::retained::{custom::HostAction, leaf::replay_and_append},
    render::Skin,
};

/// The open context menu, drawn above the tree that raised it.
pub(crate) struct ContextMenuLayer {
    host: ContextMenuHost,
    skin: Skin,
    scratch: Scene,
}

impl ContextMenuLayer {
    pub(crate) fn new(host: ContextMenuHost, skin: &Skin) -> Self {
        Self {
            host,
            skin: skin.clone(),
            scratch: Scene::new(),
        }
    }
}

impl Widget for ContextMenuLayer {
    type Action = HostAction;

    fn accepts_pointer_interaction(&self) -> bool {
        false
    }

    fn accessibility(
        &mut self,
        _ctx: &mut AccessCtx<'_>,
        _props: &PropertiesRef<'_>,
        _node: &mut AccessNode,
    ) {
    }

    fn accessibility_role(&self) -> Role {
        Role::GenericContainer
    }

    fn children_ids(&self) -> ChildrenIds {
        ChildrenIds::new()
    }

    fn find_widget_under_pointer<'ctx>(
        &'ctx self,
        _ctx: QueryCtx<'ctx>,
        _pos: Point,
    ) -> Option<WidgetRef<'ctx, dyn Widget>> {
        None
    }

    fn layout(
        &mut self,
        _ctx: &mut LayoutCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        constraints: &BoxConstraints,
    ) -> Size {
        constraints.max()
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaContextMenuLayer", id = id.trace())
    }

    fn on_pointer_event(
        &mut self,
        _ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        _event: &PointerEvent,
    ) {
    }

    fn paint(&mut self, _ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        let map = self
            .host
            .surface
            .borrow()
            .fit
            .map(|fit| affine(fit.transform()))
            .unwrap_or(Affine::IDENTITY);
        let mut surface = self.host.surface.borrow_mut();
        surface.layout(&self.skin);
        for layer in &surface.layers {
            replay_and_append(&mut self.scratch, scene, layer.draw(), layer.bounds(), map);
        }
    }

    fn register_children(&mut self, _ctx: &mut RegisterCtx<'_>) {}
}
