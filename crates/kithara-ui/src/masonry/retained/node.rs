use std::{cell::Cell, ops::Range, rc::Rc};

use kithara_platform::time::Duration;
use masonry::{
    accesskit::{Node as AccessNode, Role},
    core::{
        AccessCtx, AccessEvent, AllowRawMut, BoxConstraints, ChildrenIds, ComposeCtx, CursorIcon,
        EventCtx, LayoutCtx, PaintCtx, PointerButton as MasonryPointerButton, PointerEvent,
        PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, TextEvent, Update, UpdateCtx, Widget,
        WidgetId, WidgetMut, WidgetPod, WidgetRef, find_widget_under_pointer,
    },
    kurbo::{Affine, Point, Rect as Clip, Size as MasonrySize},
    vello::{Scene, peniko::Mix},
};
use num_traits::cast::AsPrimitive;
use tracing::{Span, trace_span};

use super::{
    Repaint,
    custom::{HostAction, describe_axes},
    leaf::{self, Leaf},
    mount::{NodeLayout, local_point},
    picker::{HostedEngine, local_ime_area, sync_ime_area},
    spot::Spot,
};
pub(crate) use crate::masonry::widgets::detent::Detent;
use crate::{
    backends::{VelloBackend, affine},
    consts,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform, replay},
    hosts::solve::{self, Limits, Size},
    interact::{
        CursorShape, Hit, Input, Outcome, PointerInput, PointerOwnership, PointerPhase,
        masonry::{
            cursor_icon, pointer_button, pointer_info, pointer_position, portable_modifiers,
            portable_pointer_id, portable_scroll, portable_text_input,
        },
    },
    layout::{FrameCorners, FrameSides},
    masonry::{
        paint::corner::{paint_node_background, paint_node_frame},
        widgets::draw_rect,
    },
    module::HitRegion,
    render::{ArtFrame, document::Ctx, presentation::Recording},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Face {
    pub(crate) background: Option<Rgba>,
    pub(crate) frame: Option<(FrameSides, Rgba, f32)>,
}

#[derive(Clone, Copy)]
pub(crate) struct Faces {
    pub(crate) idle: Face,
    pub(crate) lit: Face,
}

pub(crate) struct ButtonAccess {
    pub(crate) name: String,
    pub(crate) pressed: Option<bool>,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Node {
    pub(crate) presentation: Option<crate::render::presentation::Presentation>,
    pub(crate) recording: Option<Recording>,
    pub(crate) layer: Option<Recording>,
    pub(crate) background_gate: Option<Rc<super::built::BlockState>>,
    pub(crate) availability: Option<Rc<super::built::BlockState>>,
    pub(crate) button: Option<ButtonAccess>,
    pub(super) round: FrameCorners,
    pub(super) layout: NodeLayout,
    background: Option<Rgba>,
    pub(super) detent: Option<Detent>,
    pub(super) engine: Option<Rc<HostedEngine>>,
    frame: Option<(FrameSides, Rgba, f32)>,
    #[field(get, vis = "pub(crate)")]
    pub(super) hint: Option<String>,
    #[field(get(copy), vis = "pub(crate)")]
    hovered: bool,
    pub(super) limits: Option<Limits>,
    /// The columns that the rails of the window around this node leave clear.
    /// `None` when the node is not the content of a window.
    pub(super) clear: Option<Range<f32>>,
    pub(super) lit: Option<Faces>,
    pointer: Option<(Pt, Pt)>,
    pub(super) primary: Option<Box<dyn Fn() -> HostAction>>,
    pub(super) spot: Option<Spot>,
    declared: Size<solve::Length>,
    pub(super) transform: Transform,
    pub(super) masks: Vec<(HitRegion, Rc<Cell<Transform>>)>,
    pub(super) decorative: bool,
    children: Vec<WidgetPod<Self>>,
    double_click: bool,
    pub(crate) pointer_target: bool,
    reclaim: bool,
    pub(super) leaf_holds: Option<PointerInput>,
    pub(super) radius: f32,
}

impl Node {
    pub(crate) fn new(
        layout: NodeLayout,
        declared: Size<solve::Length>,
        children: Vec<WidgetPod<Self>>,
        background: Option<Rgba>,
        frame: Option<(FrameSides, Rgba, f32)>,
    ) -> Self {
        Self {
            presentation: None,
            recording: None,
            layer: None,
            layout,
            declared,
            children,
            background,
            frame,
            button: None,
            availability: None,
            background_gate: None,
            hint: None,
            masks: Vec::new(),
            decorative: false,
            hovered: false,
            limits: None,
            clear: None,
            primary: None,
            round: FrameCorners::EMPTY,
            radius: 0.0,
            double_click: false,
            pointer: None,
            pointer_target: false,
            reclaim: false,
            leaf_holds: None,
            engine: None,
            detent: None,
            lit: None,
            spot: None,
            transform: Transform::IDENTITY,
        }
    }

    pub(crate) fn accessible_value(&self) -> Option<&str> {
        match &self.layout {
            NodeLayout::Leaf(Leaf::Control(control)) => control.accessible_value(),
            _ => None,
        }
    }

    pub(crate) fn blocked(&self) -> bool {
        self.recording.as_ref().is_some_and(Recording::blocked)
    }

    pub(in crate::masonry) fn inherit(&mut self, old: &mut Self) -> bool {
        if !Recording::same_owner(old.recording.as_ref(), self.recording.as_ref()) {
            return false;
        }
        match (&mut self.layout, &mut old.layout) {
            (NodeLayout::Scroll(a), NodeLayout::Scroll(b)) => a.view.swap(&b.view),
            (NodeLayout::Leaf(Leaf::Control(a)), NodeLayout::Leaf(Leaf::Control(b)))
                if a.control_type() == b.control_type() =>
            {
                std::mem::swap(a, b)
            }
            _ => return false,
        }
        self.leaf_holds = old.leaf_holds.take();
        self.reclaim = true;
        true
    }

    fn bubbles_press(&self) -> bool {
        self.engine.as_ref().is_some_and(|e| e.bubbles_press())
    }

    fn carry_spot(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        self.spot
            .as_mut()
            .is_some_and(|spot| spot.carry(ctx, input, hit))
    }

    fn declares_entry(&self) -> bool {
        self.detent.as_ref().is_some_and(Detent::declares_entry)
    }

    fn detent_text_input(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>) -> bool {
        let size = ctx.size();
        self.detent
            .as_mut()
            .filter(|detent| detent.surface.editing())
            .is_some_and(|detent| {
                let area = own_box(size);
                detent.step(ctx, input, &Hit::new(None, area))
            })
    }

    fn engine_input(&self, ctx: &mut EventCtx<'_>, input: Input<'_>) -> bool {
        let Some(engine) = &self.engine else {
            return false;
        };
        let routed = if let Input::Pointer(pointer) = input {
            let routed = engine.route(
                input,
                pointer.at,
                Some(engine.press_target(ctx.target())),
                None,
            );
            if routed.focused {
                ctx.request_focus();
            }
            routed
        } else {
            let routed = engine.route(input, None, None, None);
            sync_ime_area(ctx, engine);
            routed
        };
        let outcome = routed.outcome;
        let captured = outcome.is_captured();
        if let Some(action) = outcome.value() {
            ctx.submit_action::<HostAction>(action);
        }
        if captured {
            ctx.request_render();
            ctx.set_handled();
        }
        captured
    }

    pub(crate) const fn face(&self) -> Face {
        Face {
            background: self.background,
            frame: self.frame,
        }
    }

    #[cfg(feature = "capture")]
    pub(crate) fn ink(&self) -> Option<Rgba> {
        match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.ink(),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(_)
            | NodeLayout::Scroll(_)
            | NodeLayout::Design(_)
            | NodeLayout::Stage(_)
            | NodeLayout::Stack => None,
        }
    }

    fn leaf_input(
        &mut self,
        ctx: &mut EventCtx<'_>,
        event: &PointerEvent,
        input: Input<'_>,
        hit: Hit,
    ) -> bool {
        let Some(leaf) = self.layout.leaf() else {
            return false;
        };
        let retained = self.leaf_holds.is_some();
        let outcome = leaf.input(input, hit);
        if !matches!(leaf.repaint(), Repaint::None) {
            ctx.request_anim_frame();
            ctx.request_render();
        }
        if matches!(event, PointerEvent::Down(_)) && hit.over() && self.accepts_focus() {
            ctx.request_focus();
            if self.artwork().is_some() {
                ctx.request_accessibility_update();
            }
        }
        let captured = outcome.is_captured();
        match outcome.ownership() {
            PointerOwnership::Claim if matches!(event, PointerEvent::Down(_)) => {
                ctx.capture_pointer();
                if let Input::Pointer(press) = input {
                    self.leaf_holds = Some(press);
                }
            }
            PointerOwnership::Release => self.release_leaf(ctx),
            PointerOwnership::Unchanged | PointerOwnership::Claim => {}
        }
        if let Some(action) = outcome.value() {
            ctx.request_paint_only();
            ctx.request_accessibility_update();
            ctx.submit_action::<HostAction>(action);
        }
        let exclusive = captured || retained;
        if matches!(event, PointerEvent::Up(_) | PointerEvent::Cancel(_)) {
            self.release_leaf(ctx);
        }
        if exclusive {
            ctx.set_handled();
        }
        exclusive
    }

    /// Update the face in place and report a visual change.
    pub(crate) fn light(&mut self, on: bool) -> bool {
        let flow = self.lit.is_some_and(|faces| {
            let face = if on { faces.lit } else { faces.idle };
            let moved = face != self.face();
            if let Some(gate) = &self.background_gate {
                gate.latch(face.background.is_none());
            }
            self.background = face.background;
            self.frame = face.frame;
            moved
        });
        let leaf = self.layout.leaf().is_some_and(|leaf| leaf.light(on));
        flow || leaf
    }

    fn paint_focus(&self, ctx: &PaintCtx<'_>, list: &mut DrawListBuilder) {
        let Some((area, color)) = self.engine.as_ref().and_then(|engine| engine.outline()) else {
            return;
        };
        let reach = f64::from(consts::FOCUS_REACH);
        let area = ctx
            .window_transform()
            .inverse()
            .transform_rect_bbox(area)
            .inflate(reach, reach);
        let frame = (FrameSides::default(), color, consts::FOCUS_WIDTH);
        paint_node_frame(draw_rect(area), Some(frame), FrameCorners::EMPTY, 0.0, list);
    }

    fn pointer_input(
        &mut self,
        ctx: &EventCtx<'_>,
        event: &PointerEvent,
    ) -> Option<(Input<'static>, Hit)> {
        if let Some(position) = pointer_position(event) {
            let scale = ctx.get_scale_factor();
            let at = self
                .recording
                .as_ref()
                .and_then(Recording::point)
                .unwrap_or(Pt {
                    x: (position.x / scale).as_(),
                    y: (position.y / scale).as_(),
                });
            self.pointer = Some((at, local_point(ctx.window_transform(), at.into())?));
        }
        let pointer = match event {
            PointerEvent::Down(button) => {
                self.double_click = button.state.count >= 2;
                Some((
                    PointerPhase::Down,
                    button.button.map(pointer_button),
                    button.state.count,
                ))
            }
            PointerEvent::Move(update) => Some((PointerPhase::Move, None, update.current.count)),
            PointerEvent::Up(button) => {
                let phase = if std::mem::take(&mut self.double_click) {
                    PointerPhase::DoubleClick
                } else {
                    PointerPhase::Up
                };
                Some((phase, button.button.map(pointer_button), button.state.count))
            }
            PointerEvent::Leave(_) => Some((PointerPhase::Leave, None, 0)),
            PointerEvent::Cancel(_) => Some((PointerPhase::Cancel, None, 0)),
            PointerEvent::Enter(_) | PointerEvent::Scroll(_) | PointerEvent::Gesture(_) => None,
        };
        let (window, local) = if matches!(event, PointerEvent::Leave(_) | PointerEvent::Cancel(_)) {
            (None, None)
        } else {
            self.pointer.unzip()
        };
        let size = ctx.size();
        let hit = Hit::new(local, own_box(size));
        let input = match (pointer, event) {
            (Some((PointerPhase::Cancel, ..)), PointerEvent::Cancel(info))
                if info.pointer_id.is_none() =>
            {
                Input::Pointer(PointerInput::cancel_every())
            }
            (Some((phase, button, clicks)), _) => Input::Pointer(PointerInput::new(
                portable_pointer_id(event),
                button,
                phase,
                window,
                clicks,
            )),
            (None, PointerEvent::Scroll(scroll)) => {
                Input::Wheel(portable_scroll(scroll.delta, ctx.get_scale_factor())?)
            }
            (None, _) => return None,
        };
        Some((input, hit))
    }

    /// What a primary press on a node runs.
    fn queue_pointer(&mut self, ctx: &mut EventCtx<'_>, event: &PointerEvent) {
        let (PointerEvent::Down(button), Some(action)) = (event, &self.primary) else {
            return;
        };
        if matches!(button.button, Some(MasonryPointerButton::Primary) | None) {
            ctx.submit_action::<HostAction>(action());
            ctx.set_handled();
        }
    }

    pub(crate) fn refresh(&mut self, ctx: Ctx<'_, '_>) -> bool {
        self.layout.leaf().is_some_and(|leaf| leaf.refresh(ctx))
    }

    /// A pose with no inverse leaves no point of this node's picture under
    /// the pointer, so the leaf is handed none. A gesture it was holding ends
    /// as cancelled, the one thing it can still be told truthfully.
    fn refuse_pointer(&mut self, ctx: &mut EventCtx<'_>, event: &PointerEvent) {
        tracing::warn!(
            widget = ctx.widget_id().to_raw(),
            "pointer input refused: the pose has no inverse"
        );
        if self.leaf_holds.is_none() {
            return;
        }
        let cancel = PointerEvent::Cancel(*pointer_info(event));
        let input = Input::Pointer(PointerInput::new(
            portable_pointer_id(event),
            None,
            PointerPhase::Cancel,
            None,
            0,
        ));
        let size = ctx.size();
        let area = own_box(size);
        self.leaf_input(ctx, &cancel, input, Hit::new(None, area));
    }

    fn route_text_input(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>) {
        if matches!(self.layout, NodeLayout::Leaf(Leaf::Custom { .. })) && !ctx.is_focus_target() {
            return;
        }
        if self.detent_text_input(ctx, input) || self.leaf_text_input(ctx, input) {
            return;
        }
        self.engine_input(ctx, input);
    }

    /// Offers this node's viewport an input, and answers whether it took it.
    fn scroll_input(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        let outcome = self.layout.scroll(input, hit);
        let ownership = outcome.ownership();
        if matches!(ownership, PointerOwnership::Claim) {
            ctx.capture_pointer();
        }
        if outcome.has_value() {
            ctx.request_layout();
        }
        if outcome.has_value() || !matches!(ownership, PointerOwnership::Unchanged) {
            ctx.request_anim_frame();
        }
        if outcome.is_captured() {
            ctx.set_handled();
        }
        outcome != Outcome::IGNORED
    }

    fn step_surface(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        self.detent
            .as_mut()
            .is_some_and(|detent| detent.step(ctx, input, hit))
    }

    /// Offers this rack a key, and answers whether the rack took it.
    pub(crate) fn take_key(this: &mut WidgetMut<'_, Self>, key: Input<'_>) -> Outcome<f32> {
        let hit = Hit::new(None, own_box(this.ctx.size()));
        this.widget.layout.scroll(key, &hit)
    }

    fn unavailable(&self) -> bool {
        self.availability.as_ref().is_some_and(|s| s.is_hidden())
    }

    delegate::delegate! {
        to self.layout {
            pub(crate) fn artwork(&self) -> Option<&ArtFrame>;
            #[expr($.and_then(Leaf::text_size))]
            #[call(leaf)]
            pub(crate) fn text_size(&mut self) -> Option<Size>;
        }
    }
}

/// Checks whether `node`'s masks and decorative flags admit `pos`.
pub(crate) fn admits_pointer(node: &Node, ctx: &QueryCtx<'_>, pos: Point) -> bool {
    if node.decorative
        || !node.transform.is_invertible()
        || node.recording.as_ref().is_some_and(Recording::excluded)
    {
        return false;
    }
    let hit = local_hit(ctx, pos);
    if let NodeLayout::Leaf(Leaf::Custom { widget, .. }) = &node.layout
        && !widget.hit_test(hit)
    {
        return false;
    }
    let Some(at) = hit.at() else {
        return false;
    };
    if node
        .artwork()
        .is_some_and(|frame| frame.index_at(hit.area(), at).is_none())
    {
        return false;
    }
    for (region, frame) in &node.masks {
        let local = if frame.get() == node.transform {
            at
        } else {
            let parent = ctx.window_transform() * affine(node.transform).inverse();
            let Some(local) = local_point(parent * affine(frame.get()), pos) else {
                return false;
            };
            local
        };
        if !region.contains(local) {
            return false;
        }
    }
    node.clear
        .as_ref()
        .is_none_or(|clear| clear.contains(&at.x))
}

/// Where a point of the window is in the box of a widget.
fn local_hit(ctx: &QueryCtx<'_>, at: Point) -> Hit {
    Hit::new(local_point(ctx.window_transform(), at), own_box(ctx.size()))
}

impl AllowRawMut for Node {}

impl Widget for Node {
    type Action = HostAction;

    fn accepts_focus(&self) -> bool {
        self.artwork()
            .is_none_or(|frame| frame.control.presses.keys)
            && (self.layout.accepts_input() || self.engine.is_some() || self.declares_entry())
    }

    /// A leaf with a picture or hover hint opts in even when the engine
    /// owns its gesture. Hover edges only reach widgets that Masonry marks
    /// as taking the pointer.
    fn accepts_pointer_interaction(&self) -> bool {
        self.pointer_target
            || self.primary.is_some()
            || self.bubbles_press()
            || self.detent.is_some()
            || self.spot.as_ref().is_some_and(Spot::grips)
            || self.layout.accepts_input()
            || self.layout.reads_pointer()
    }

    fn accepts_text_input(&self) -> bool {
        self.layout.accepts_text_input()
            || self.declares_entry()
            || self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.accepts_text_input())
    }

    fn accessibility(
        &mut self,
        ctx: &mut AccessCtx<'_>,
        _props: &PropertiesRef<'_>,
        node: &mut AccessNode,
    ) {
        if self.unavailable() {
            return;
        }
        leaf::describe(
            node,
            &self.layout,
            self.button.as_ref(),
            self.hint.as_deref(),
            ctx.is_focus_target(),
        );
        if let Some(value) = self.accessible_value() {
            node.set_value(value);
        }
        if let Some(focused) = self.engine.as_ref().and_then(|engine| engine.focused()) {
            node.set_active_descendant(focused.into());
        }
        if let Some(axes) = self.axes() {
            describe_axes(node, axes);
        }
    }

    fn accessibility_role(&self) -> Role {
        if self.artwork().is_some() {
            return Role::Button;
        }
        if self.accessible_value().is_some() {
            Role::ComboBox
        } else if self.axes().is_some() {
            Role::Slider
        } else {
            Role::GenericContainer
        }
    }

    fn children_ids(&self) -> ChildrenIds {
        self.children.iter().map(WidgetPod::id).collect()
    }

    fn compose(&mut self, ctx: &mut ComposeCtx<'_>) {
        if let Some(engine) = &self.engine {
            if let Some(area) = local_ime_area(engine, ctx.window_transform()) {
                ctx.set_ime_area(area);
            } else {
                ctx.clear_ime_area();
            }
        }
    }

    /// The rails of a rack lie over its content, so the pointer finds the rack
    /// there and not the content.
    fn find_widget_under_pointer<'ctx>(
        &'ctx self,
        ctx: QueryCtx<'ctx>,
        pos: Point,
    ) -> Option<WidgetRef<'ctx, dyn Widget>> {
        let pos = match &self.layer {
            Some(layer) => layer.point()?.into(),
            None => pos,
        };
        if !admits_pointer(self, &ctx, pos) {
            return None;
        }
        let id = ctx.widget_id();
        find_widget_under_pointer(self, ctx, pos).filter(|hit| {
            hit.ctx().widget_id() != id
                || !self
                    .background_gate
                    .as_ref()
                    .is_some_and(|gate| gate.is_hidden())
        })
    }

    fn get_cursor(&self, ctx: &QueryCtx<'_>, pos: Point) -> CursorIcon {
        let hit = local_hit(ctx, pos);
        if let Some(spot) = &self.spot
            && spot.grips()
            && hit.over()
        {
            return cursor_icon(spot.cursor());
        }
        if let Some(detent) = &self.detent {
            return cursor_icon(detent.cursor(&hit));
        }
        let leaf = match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.cursor(&hit),
            NodeLayout::Scroll(viewport) => viewport.cursor(&hit),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(_)
            | NodeLayout::Design(_)
            | NodeLayout::Stage(_)
            | NodeLayout::Stack => CursorShape::None,
        };
        cursor_icon(leaf)
    }

    fn layout(
        &mut self,
        ctx: &mut LayoutCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        constraints: &BoxConstraints,
    ) -> MasonrySize {
        let limits = self.limits.unwrap_or_else(|| {
            Limits::new(
                Size::new(
                    constraints.min().width.as_(),
                    constraints.min().height.as_(),
                ),
                Size::new(
                    constraints.max().width.as_(),
                    constraints.max().height.as_(),
                ),
            )
        });
        let size = self
            .layout
            .layout(ctx, &mut self.children, limits, self.declared);
        MasonrySize::new(f64::from(size.width), f64::from(size.height))
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaMasonryNode", id = id.trace())
    }

    fn on_access_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        event: &AccessEvent,
    ) {
        if !self.blocked() {
            self.axis_action(ctx, event);
        }
    }

    fn on_anim_frame(
        &mut self,
        ctx: &mut UpdateCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        interval: u64,
    ) {
        if ctx.is_stashed() {
            return;
        }
        if let Some(leaf) = self.layout.leaf() {
            let repaint = leaf.repaint();
            if let Some(action) = leaf.frame(Duration::from_nanos(interval)) {
                ctx.submit_action::<HostAction>(action);
            }
            leaf.animate(ctx, repaint);
        }
        if let Some(animating) = self.layout.thumb_animating() {
            ctx.request_render();
            if animating {
                ctx.request_anim_frame();
            }
        }
    }

    fn on_pointer_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        event: &PointerEvent,
    ) {
        if std::mem::take(&mut self.reclaim) && matches!(event, PointerEvent::Down(_)) {
            ctx.capture_pointer();
            ctx.set_handled();
            return;
        }
        if !self.transform.is_invertible()
            || (self.blocked() && !matches!(event, PointerEvent::Cancel(_)))
        {
            self.refuse_pointer(ctx, event);
            return;
        }
        let Some((input, hit)) = self.pointer_input(ctx, event) else {
            self.queue_pointer(ctx, event);
            return;
        };
        if self.scroll_input(ctx, input, &hit) {
            return;
        }
        if self.carry_spot(ctx, input, &hit) {
            return;
        }
        if self.step_surface(ctx, input, &hit) {
            return;
        }
        if self.leaf_holds.is_some() {
            self.leaf_input(ctx, event, input, hit);
            return;
        }
        if self.leaf_input(ctx, event, input, hit) || self.leaf_holds.is_some() {
            return;
        }
        if matches!(event, PointerEvent::Down(_))
            && self.bubbles_press()
            && self.engine_input(ctx, input)
        {
            return;
        }
        self.queue_pointer(ctx, event);
    }

    fn on_text_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        event: &TextEvent,
    ) {
        if self.blocked() && !matches!(event, TextEvent::WindowFocusChange(false)) {
            return;
        }
        if matches!(event, TextEvent::WindowFocusChange(false)) {
            self.layout.clear_control_focus();
            if self.detent.as_mut().is_some_and(Detent::close) {
                ctx.resign_focus();
                ctx.request_render();
            }
        }
        if let TextEvent::Keyboard(event) = event {
            if event.repeat && self.artwork().is_some() {
                return;
            }
            let modifiers = portable_modifiers(event.modifiers);
            self.route_text_input(ctx, Input::ModifiersChanged(modifiers));
        }
        if let Some(input) = portable_text_input(event) {
            self.route_text_input(ctx, input);
        }
    }

    fn paint(&mut self, ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        let size = ctx.size();
        if self.unavailable() {
            return;
        }
        let bounds = own_box(size);
        if let Some(presentation) = &self.presentation {
            let map = ctx.window_transform();
            let [xx, yx, xy, yy, dx, dy] = map.as_coeffs().map(AsPrimitive::as_);
            let parent = Transform {
                xx,
                yx,
                xy,
                yy,
                dx,
                dy,
            };
            presentation.paint(bounds, parent, |sample, group| {
                let Some(clip) = sample.clip else { return };
                let mut local = Scene::new();
                for part in group.picture.iter() {
                    let mut piece = Scene::new();
                    replay(&part.list, &mut VelloBackend::new(&mut piece));
                    local.append(&piece, Some(affine(part.map())));
                }
                let mask = Clip::new(
                    clip.x.into(),
                    clip.y.into(),
                    (clip.x + clip.w).into(),
                    (clip.y + clip.h).into(),
                );
                scene.push_layer(Mix::Normal, sample.state.opacity, Affine::IDENTITY, &mask);
                scene.append(&local, Some(affine(sample.state.pose.matrix())));
                scene.pop_layer();
            });

            return;
        }
        let scale: f32 = ctx.get_scale_factor().as_();
        let mut list = DrawListBuilder::default();
        paint_node_background(bounds, self.background, self.round, self.radius, &mut list);
        replay(&list.finish(), &mut VelloBackend::new(scene));
        if let Some(leaf) = self.layout.leaf() {
            let recording = self.recording.as_ref().map(|rec| {
                let [xx, yx, xy, yy, x, y] =
                    ctx.window_transform().as_coeffs().map(AsPrimitive::as_);
                (
                    rec,
                    Rect { x, y, ..bounds },
                    Transform {
                        xx,
                        yx,
                        xy,
                        yy,
                        ..Transform::IDENTITY
                    },
                )
            });
            leaf.paint(bounds, scale, scene, recording);
        }
    }

    /// Draws overlays above children: a scroll indicator sits above rows,
    /// and a frame sits on the box edge. Masonry appends this scene after
    /// children and outside the clip, right on the node's edge.
    fn post_paint(
        &mut self,
        ctx: &mut PaintCtx<'_>,
        _props: &PropertiesRef<'_>,
        scene: &mut Scene,
    ) {
        let size = ctx.size();
        let mut list = DrawListBuilder::default();
        let bounds = own_box(size);
        self.layout.indicate(bounds, ctx.has_hovered(), &mut list);
        if let Some(detent) = &self.detent {
            detent.paint(bounds, &mut list);
        }
        paint_node_frame(bounds, self.frame, self.round, self.radius, &mut list);
        self.paint_focus(ctx, &mut list);
        replay(&list.finish(), &mut VelloBackend::new(scene));
    }

    fn register_children(&mut self, ctx: &mut RegisterCtx<'_>) {
        for child in &mut self.children {
            ctx.register_child(child);
        }
    }

    fn update(&mut self, ctx: &mut UpdateCtx<'_>, _props: &mut PropertiesMut<'_>, event: &Update) {
        if matches!(event, Update::StashedChanged(true)) {
            self.cancel_leaf(ctx);
        }
        if matches!(event, Update::WidgetAdded | Update::StashedChanged(false))
            && let Some(leaf) = self.layout.leaf()
        {
            leaf.added(ctx);
        }
        if let Update::HoveredChanged(hovered) = event {
            self.hovered = *hovered;
            let leaf_changed = self.layout.leaf().is_some_and(|leaf| leaf.hover(*hovered));
            if leaf_changed || self.hint.is_some() {
                ctx.request_render();
            }
        }
        if matches!(
            event,
            Update::HoveredChanged(_) | Update::ChildHoveredChanged(_)
        ) && self.layout.thumb_animating().is_some()
        {
            ctx.request_render();
        }
        if matches!(event, Update::FocusChanged(false)) {
            self.layout.clear_control_focus();
            if let Some(engine) = &self.engine {
                engine.clear_focus();
            }
            if self.detent.as_mut().is_some_and(Detent::close) {
                ctx.request_render();
            }
        }
    }
}

pub(super) fn own_box(size: MasonrySize) -> Rect {
    Rect {
        x: 0.0,
        y: 0.0,
        w: size.width.as_(),
        h: size.height.as_(),
    }
}

#[cfg(all(test, feature = "capture"))]
pub(super) fn mounted_text(node: &Node) -> &str {
    let NodeLayout::Leaf(Leaf::Text { content, .. }) = &node.layout else {
        panic!("expected a mounted text leaf")
    };
    content
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::draw::{DrawCmd, Geom};

    /// The node the checks below paint.
    mod consts {
        use super::{Rect, Rgba};

        /// A box wide enough to tell one side of a frame from another.
        pub(super) const BOX: Rect = Rect {
            h: 40.0,
            w: 100.0,
            x: 0.0,
            y: 0.0,
        };

        /// The colour its frame is drawn in.
        pub(super) const INK: Rgba = Rgba {
            a: 1.0,
            b: 0.5,
            g: 0.4,
            r: 0.3,
        };

        /// The ground it lays down under its children.
        pub(super) const PAPER: Rgba = Rgba {
            a: 1.0,
            b: 0.1,
            g: 0.1,
            r: 0.1,
        };
    }

    fn framed() -> Node {
        Node::new(
            NodeLayout::Leaf(Leaf::Empty),
            Size::new(solve::Length::Fill, solve::Length::Fill),
            Vec::new(),
            Some(consts::PAPER),
            Some((FrameSides::default(), consts::INK, 1.0)),
        )
    }

    /// The same node, standing at every corner of a window the skin rounds.
    fn at_a_window_corner() -> Node {
        let mut node = framed();
        node.set_round(FrameCorners::ALL, 6.0);
        node
    }

    fn painted(node: &Node, paint: impl FnOnce(&Node, &mut DrawListBuilder)) -> Vec<DrawCmd> {
        let mut list = DrawListBuilder::default();
        paint(node, &mut list);
        list.finish().commands().to_vec()
    }

    fn drawn(paint: impl FnOnce(&Node, &mut DrawListBuilder)) -> Vec<DrawCmd> {
        let node = framed();
        let mut list = DrawListBuilder::default();
        paint(&node, &mut list);
        list.finish().commands().to_vec()
    }

    fn rects(commands: &[DrawCmd]) -> Vec<Rect> {
        commands
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    ..
                } => Some(*rect),
                _ => None,
            })
            .collect()
    }

    #[kithara::test]
    fn the_pass_under_a_node_s_children_lays_down_its_ground_alone() {
        let commands = drawn(|node, list| {
            paint_node_background(consts::BOX, node.background, node.round, node.radius, list);
        });

        assert_eq!(
            rects(&commands),
            vec![consts::BOX],
            "the pass children paint over must carry the ground and nothing else: {commands:?}"
        );
    }

    #[kithara::test]
    fn a_node_puts_every_side_of_its_frame_in_the_pass_over_its_children() {
        let commands = drawn(|node, list| {
            paint_node_frame(consts::BOX, node.frame, node.round, node.radius, list);
        });

        assert_eq!(
            rects(&commands),
            vec![
                Rect {
                    h: 1.0,
                    w: consts::BOX.w,
                    x: consts::BOX.x,
                    y: consts::BOX.y,
                },
                Rect {
                    h: consts::BOX.h,
                    w: 1.0,
                    x: consts::BOX.x + consts::BOX.w - 1.0,
                    y: consts::BOX.y,
                },
                Rect {
                    h: 1.0,
                    w: consts::BOX.w,
                    x: consts::BOX.x,
                    y: consts::BOX.y + consts::BOX.h - 1.0,
                },
                Rect {
                    h: consts::BOX.h,
                    w: 1.0,
                    x: consts::BOX.x,
                    y: consts::BOX.y,
                },
            ],
            "each side belongs just inside the box it frames: {commands:?}"
        );
    }

    #[kithara::test]
    fn a_node_at_a_window_corner_lays_its_ground_down_as_a_path() {
        let commands = painted(&at_a_window_corner(), |node, list| {
            paint_node_background(consts::BOX, node.background, node.round, node.radius, list);
        });

        assert!(
            matches!(
                commands.as_slice(),
                [DrawCmd::Fill {
                    geom: Geom::Path(_),
                    ..
                }]
            ),
            "a rounded ground is one path: {commands:?}"
        );
    }

    #[kithara::test]
    fn a_node_at_a_window_corner_draws_its_frame_as_one_band() {
        let commands = painted(&at_a_window_corner(), |node, list| {
            paint_node_frame(consts::BOX, node.frame, node.round, node.radius, list);
        });

        assert!(
            matches!(commands.as_slice(), [DrawCmd::Clip { .. }]),
            "a rounded frame is one clipped band: {commands:?}"
        );
    }

    #[kithara::test]
    fn a_radius_alone_does_not_round_a_node_away_from_the_window_corner() {
        let mut node = framed();
        node.set_round(FrameCorners::EMPTY, 6.0);

        let commands = painted(&node, |node, list| {
            paint_node_frame(consts::BOX, node.frame, node.round, node.radius, list);
        });

        assert_eq!(rects(&commands).len(), 4, "{commands:?}");
    }

    #[kithara::test]
    fn a_node_with_no_frame_draws_nothing_over_its_children() {
        let node = Node::new(
            NodeLayout::Leaf(Leaf::Empty),
            Size::new(solve::Length::Fill, solve::Length::Fill),
            Vec::new(),
            Some(consts::PAPER),
            None,
        );
        let mut list = DrawListBuilder::default();
        paint_node_frame(consts::BOX, node.frame, node.round, node.radius, &mut list);

        assert!(
            list.finish().commands().is_empty(),
            "a node the skin gives no frame must leave the pass over its children empty"
        );
    }
}
