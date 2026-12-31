use std::rc::Rc;

use masonry::{
    accesskit::{Node as AccessNode, Role},
    core::{
        AccessCtx, BoxConstraints, ChildrenIds, EventCtx, LayoutCtx, PaintCtx, PointerEvent,
        PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, Widget, WidgetId, WidgetRef,
    },
    kurbo::{Point, Size},
    vello::Scene,
};
use tracing::{Span, trace_span};

use super::{custom::HostAction, leaf::replay_and_append, picker::HostedEngine};
use crate::{render::Skin, shaping::TextContext};

/// The open scope menu, drawn above the tree that raised it.
///
/// The menu sits outside any control box. It hangs over content below
/// as a layer, not a child. Its state lives in the engine: pressing the
/// face opens it and pressing an option closes it. This layer draws only
/// open state, so it holds the engine instead of a picture.
///
/// It takes no pointer events. The root handles an open menu before the
/// tree sees the press. A recognizer here would duplicate ownership.
pub(crate) struct PickerLayer {
    engine: Rc<HostedEngine>,
    /// Encoding buffer the paint pass refills instead of allocating a new one
    /// per frame; `Scene::reset` keeps the capacity already grown into.
    scratch: Scene,
    text: TextContext,
}

impl PickerLayer {
    pub(crate) fn new(engine: Rc<HostedEngine>, skin: &Skin) -> Self {
        Self {
            engine,
            scratch: Scene::new(),
            text: TextContext::from(skin.text_resources.as_ref()),
        }
    }
}

impl Widget for PickerLayer {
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
        let room = constraints.max();
        self.engine.set_menu_room(room.to_rect());
        room
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaPickerLayer", id = id.trace())
    }

    fn on_pointer_event(
        &mut self,
        _ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        _event: &PointerEvent,
    ) {
    }

    fn paint(&mut self, _ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        let Some(open) = self.engine.open_picker() else {
            return;
        };
        let layer = open.menu.look.layer(
            &mut self.text,
            open.bounds,
            open.menu.items.iter().map(String::as_str),
            (open.highlighted, open.menu.selected),
        );
        replay_and_append(
            &mut self.scratch,
            scene,
            layer.draw(),
            layer.bounds(),
            open.node.map.get(),
        );
    }

    fn register_children(&mut self, _ctx: &mut RegisterCtx<'_>) {}
}
