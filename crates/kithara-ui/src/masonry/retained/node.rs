use std::{ops::Range, rc::Rc};

use kithara_platform::time::Duration;
use masonry::{
    accesskit::{Node as AccessNode, Role, Toggled},
    core::{
        AccessCtx, AllowRawMut, BoxConstraints, ChildrenIds, ComposeCtx, CursorIcon, EventCtx,
        LayoutCtx, PaintCtx, PointerButton as MasonryPointerButton, PointerEvent, PropertiesMut,
        PropertiesRef, QueryCtx, RegisterCtx, TextEvent, Update, UpdateCtx, Widget, WidgetId,
        WidgetMut, WidgetPod, WidgetRef, find_widget_under_pointer,
    },
    kurbo::{Point, Size as MasonrySize},
    vello::Scene,
};
use num_traits::cast::AsPrimitive;
use tracing::{Span, trace_span};

use super::{
    Repaint,
    custom::HostAction,
    leaf::Leaf,
    mount::NodeLayout,
    picker::{HostedEngine, local_ime_area, sync_ime_area},
    spot::Spot,
};
pub(crate) use crate::masonry::widgets::detent::Detent;
use crate::{
    backends::VelloBackend,
    consts,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform, replay},
    hosts::{
        solve::{self, Limits, Size},
        vis::VisFrame,
    },
    interact::{
        CursorShape, Hit, Input, Outcome, PointerInput, PointerOwnership, PointerPhase,
        masonry::{
            cursor_icon, pointer_button, pointer_info, pointer_position, portable_modifiers,
            portable_pointer_id, portable_scroll, portable_text_input,
        },
    },
    layout::{FrameCorners, FrameSides},
    masonry::{
        external::ExternalImageDeclaration,
        paint::corner::{paint_node_background, paint_node_frame},
        shader::ShaderDeclaration,
        widgets::draw_rect,
    },
    render::{ReadValue, document::Ctx},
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
    pub(crate) background_gate: Option<Rc<super::built::BlockState>>,
    pub(crate) availability: Option<Rc<super::built::BlockState>>,
    pub(crate) button: Option<ButtonAccess>,
    round: FrameCorners,
    layout: NodeLayout,
    background: Option<Rgba>,
    detent: Option<Detent>,
    engine: Option<Rc<HostedEngine>>,
    frame: Option<(FrameSides, Rgba, f32)>,
    #[field(get, vis = "pub(crate)")]
    hint: Option<String>,
    #[field(get(copy), vis = "pub(crate)")]
    hovered: bool,
    limits: Option<Limits>,
    /// The columns that the rails of the window around this node leave clear.
    /// `None` when the node is not the content of a window.
    clear: Option<Range<f32>>,
    lit: Option<Faces>,
    pointer: Option<(Pt, Pt)>,
    primary: Option<Box<dyn Fn() -> HostAction>>,
    spot: Option<Spot>,
    declared: Size<solve::Length>,
    transform: Transform,
    children: Vec<WidgetPod<Self>>,
    double_click: bool,
    pub(crate) pointer_target: bool,
    leaf_holds: bool,
    radius: f32,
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
            layout,
            declared,
            children,
            background,
            frame,
            button: None,
            availability: None,
            background_gate: None,
            hint: None,
            hovered: false,
            limits: None,
            clear: None,
            primary: None,
            round: FrameCorners::EMPTY,
            radius: 0.0,
            double_click: false,
            pointer: None,
            pointer_target: false,
            leaf_holds: false,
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

    fn bubbles_press(&self) -> bool {
        self.engine.as_ref().is_some_and(|e| e.bubbles_press())
    }

    fn carry_spot(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        self.spot
            .as_mut()
            .is_some_and(|spot| spot.carry(ctx, input, hit))
    }

    pub(crate) fn child_spot(ctx: &mut LayoutCtx<'_>, child: &mut WidgetPod<Self>) -> Option<Pt> {
        let (node, _raw) = ctx.get_raw_mut(child);
        node.spot_at()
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
            let routed = engine.route(input, pointer.at);
            if routed.focused {
                ctx.request_focus();
            }
            routed
        } else {
            let routed = engine.route(input, None);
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
            | NodeLayout::Stack
            | NodeLayout::Stage(_) => None,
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
        let retained = self.leaf_holds;
        let outcome = leaf.input(input, hit);
        if !matches!(leaf.repaint(), Repaint::None) {
            ctx.request_anim_frame();
            ctx.request_render();
        }
        if matches!(event, PointerEvent::Down(_)) && hit.over() {
            ctx.request_focus();
        }
        let captured = outcome.is_captured();
        match outcome.ownership() {
            PointerOwnership::Claim if matches!(event, PointerEvent::Down(_)) => {
                ctx.capture_pointer();
                self.leaf_holds = true;
            }
            PointerOwnership::Release if retained => {
                ctx.release_pointer();
                self.leaf_holds = false;
            }
            PointerOwnership::Unchanged | PointerOwnership::Claim | PointerOwnership::Release => {}
        }
        if let Some(action) = outcome.value() {
            ctx.submit_action::<HostAction>(action);
        }
        let exclusive = captured || retained;
        if retained
            && self.leaf_holds
            && matches!(event, PointerEvent::Up(_) | PointerEvent::Cancel(_))
        {
            ctx.release_pointer();
            self.leaf_holds = false;
        }
        if exclusive {
            ctx.set_handled();
        }
        exclusive
    }

    fn leaf_text_input(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>) -> bool {
        let Some(leaf) = self.layout.leaf() else {
            return false;
        };
        let size = ctx.size();
        let outcome = leaf.input(input, Hit::new(None, own_box(size)));
        if !matches!(leaf.repaint(), Repaint::None) {
            ctx.request_anim_frame();
            ctx.request_render();
        }
        let captured = outcome.is_captured();
        if let Some(action) = outcome.value() {
            ctx.submit_action::<HostAction>(action);
        }
        if captured {
            ctx.set_handled();
        }
        captured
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
            let local = ctx.local_position(position);
            self.pointer = Some((
                Pt {
                    x: (position.x / scale).as_(),
                    y: (position.y / scale).as_(),
                },
                Pt {
                    x: local.x.as_(),
                    y: local.y.as_(),
                },
            ));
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
        if !self.leaf_holds {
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
        if self.detent_text_input(ctx, input) || self.leaf_text_input(ctx, input) {
            return;
        }
        self.engine_input(ctx, input);
    }

    pub(crate) fn take_key(this: &mut WidgetMut<'_, Self>, key: Input<'_>) -> bool {
        let hit = Hit::new(None, own_box(this.ctx.size()));
        let outcome = this.widget.layout.scroll(key, &hit);
        if outcome.has_value() {
            this.ctx.request_layout();
        }
        outcome.is_captured()
    }
}

/// A child can claim the pointer before the viewport handles the press.
impl Node {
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

    pub(crate) fn set_child_limits(
        ctx: &mut LayoutCtx<'_>,
        child: &mut WidgetPod<Self>,
        limits: Limits,
    ) {
        let (node, mut raw) = ctx.get_raw_mut(child);
        if node.limits != Some(limits) {
            node.limits = Some(limits);
            raw.request_layout();
        }
    }

    /// Tells the content of a window which columns its rails leave clear.
    pub(crate) fn set_clear(
        ctx: &mut LayoutCtx<'_>,
        child: &mut WidgetPod<Self>,
        clear: Range<f32>,
    ) {
        ctx.get_raw_mut(child).0.clear = Some(clear);
    }

    pub(crate) const fn set_faces(&mut self, faces: Faces) {
        self.lit = Some(faces);
    }

    /// Shows the value an engine just published for this node's control, without
    /// waiting for the rebuild that follows the gesture.
    pub(crate) fn show_live(&mut self, value: &ReadValue<'_>) -> bool {
        if let Some(detent) = &mut self.detent {
            detent.show(value);
        }
        self.layout.leaf().is_some_and(|leaf| leaf.set_read(value))
    }

    fn step_surface(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>, hit: &Hit) -> bool {
        self.detent
            .as_mut()
            .is_some_and(|detent| detent.step(ctx, input, hit))
    }

    pub(crate) fn text_size(&mut self) -> Option<Size> {
        self.layout.leaf().and_then(Leaf::text_size)
    }

    pub(crate) fn tint_background(&mut self, color: Rgba, on: bool) -> bool {
        if let Some(faces) = &mut self.lit {
            faces.lit.background = Some(color);
        }
        self.light(on)
    }

    pub(crate) fn tint_text(
        &mut self,
        role: crate::skin::ColorRole,
        color: Rgba,
        on: bool,
        active_uses_base: bool,
    ) -> bool {
        self.layout
            .leaf()
            .is_some_and(|leaf| leaf.tint_text(role, color, on, active_uses_base))
    }

    fn unavailable(&self) -> bool {
        self.availability.as_ref().is_some_and(|s| s.is_hidden())
    }
}

/// What a primary press on a node runs.
impl Node {
    fn queue_pointer(&mut self, ctx: &mut EventCtx<'_>, event: &PointerEvent) {
        let (PointerEvent::Down(button), Some(action)) = (event, &self.primary) else {
            return;
        };
        if matches!(button.button, Some(MasonryPointerButton::Primary) | None) {
            ctx.submit_action::<HostAction>(action());
            ctx.set_handled();
        }
    }
}

/// What the render root reads from a node after paint to declare to
/// the host. Includes its shader target, Vis frame, and device pictures.
impl Node {
    pub(crate) fn external_images(&self) -> &[ExternalImageDeclaration] {
        match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.external_images(),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(_)
            | NodeLayout::Scroll(_)
            | NodeLayout::Stack
            | NodeLayout::Stage(_) => &[],
        }
    }

    pub(crate) fn shader_declaration(&self) -> Option<ShaderDeclaration> {
        match &self.layout {
            NodeLayout::Leaf(leaf) => leaf.shader_declaration(),
            NodeLayout::Flex(_)
            | NodeLayout::Measured(_)
            | NodeLayout::Scroll(_)
            | NodeLayout::Stack
            | NodeLayout::Stage(_) => None,
        }
    }

    pub(crate) fn vis_frame(&self) -> Option<VisFrame> {
        match &self.layout {
            NodeLayout::Leaf(Leaf::Vis(vis)) => vis.frame(),
            NodeLayout::Leaf(
                Leaf::Empty
                | Leaf::Control(_)
                | Leaf::Text { .. }
                | Leaf::Custom { .. }
                | Leaf::Shader(_),
            )
            | NodeLayout::Flex(_)
            | NodeLayout::Measured(_)
            | NodeLayout::Scroll(_)
            | NodeLayout::Stack
            | NodeLayout::Stage(_) => None,
        }
    }
}

/// The mount and the render root update retained state through these methods.
impl Node {
    pub(crate) fn close_entry(mut widget: WidgetMut<'_, dyn Widget>) {
        let mut node = widget.downcast::<Self>();
        if node.widget.detent.as_mut().is_some_and(Detent::close) {
            node.ctx.request_render();
        }
    }

    pub(crate) fn invalidate(mut widget: WidgetMut<'_, dyn Widget>) {
        let mut node = widget.downcast::<Self>();
        node.ctx.request_render();
        if node
            .widget
            .layout
            .leaf()
            .is_some_and(|leaf| leaf.repaint() != Repaint::None)
        {
            node.ctx.request_anim_frame();
        }
    }

    /// Whether the host must declare this node. True for a leaf with its
    /// own draw pass, or a custom widget whose pictures can live on device.
    pub(crate) const fn is_native(&self) -> bool {
        matches!(
            &self.layout,
            NodeLayout::Leaf(Leaf::Custom { .. } | Leaf::Shader(_) | Leaf::Vis(_))
        )
    }

    pub(crate) fn move_spot(&mut self, at: Pt) -> bool {
        self.spot.as_mut().is_some_and(|spot| spot.move_to(at))
    }

    /// Keep the inverse for pointer input. Transform changes preserve measured size.
    pub(crate) fn place(&mut self, transform: Transform) -> bool {
        let moved = self.transform != transform;
        self.transform = transform;
        moved
    }

    pub(crate) fn set_detent(&mut self, detent: Detent) {
        self.detent = Some(detent);
    }

    pub(crate) fn set_engine(&mut self, engine: Rc<HostedEngine>) {
        self.engine = Some(engine);
    }

    pub(crate) fn set_hint(&mut self, hint: Option<String>) -> bool {
        let changed = self.hint != hint;
        self.hint = hint;
        changed
    }

    pub(crate) fn set_pressed(&mut self, pressed: bool) -> bool {
        self.button
            .as_mut()
            .is_some_and(|button| button.pressed.replace(pressed) != Some(pressed))
    }

    pub(crate) fn set_primary(&mut self, primary: Box<dyn Fn() -> HostAction>) {
        self.primary = Some(primary);
    }

    pub(crate) const fn set_round(&mut self, round: FrameCorners, radius: f32) {
        self.round = round;
        self.radius = radius;
    }

    pub(crate) fn set_spot(&mut self, spot: Spot) {
        self.spot = Some(spot);
    }

    pub(crate) fn spot_at(&self) -> Option<Pt> {
        self.spot.as_ref().map(Spot::at)
    }
}

/// Where a point of the window is in the box of a widget.
fn local_hit(ctx: &QueryCtx<'_>, at: Point) -> Hit {
    let local = ctx.window_transform().inverse() * at;
    Hit::new(
        Some(Pt {
            x: local.x.as_(),
            y: local.y.as_(),
        }),
        own_box(ctx.size()),
    )
}

impl AllowRawMut for Node {}

impl Widget for Node {
    type Action = HostAction;

    fn accepts_focus(&self) -> bool {
        self.layout.accepts_input() || self.engine.is_some() || self.declares_entry()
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
        _ctx: &mut AccessCtx<'_>,
        _props: &PropertiesRef<'_>,
        node: &mut AccessNode,
    ) {
        if self.unavailable() {
            return;
        }
        if let NodeLayout::Leaf(leaf) = &self.layout {
            leaf.describe(node);
        }
        if let Some(button) = &self.button {
            node.set_role(Role::Button);
            node.set_label(button.name.as_str());
            if let Some(pressed) = button.pressed {
                node.set_toggled(Toggled::from(pressed));
            }
        }
        if let Some(value) = self.accessible_value() {
            node.set_value(value);
        }
        if let Some(hint) = &self.hint {
            if node.role() == Role::Slider && node.label().is_none() {
                node.set_label(hint.as_str());
            }
            node.set_tooltip(hint.as_str());
        }
        if let Some(focused) = self.engine.as_ref().and_then(|engine| engine.focused()) {
            node.set_active_descendant(focused.into());
        }
    }

    fn accessibility_role(&self) -> Role {
        if self.accessible_value().is_some() {
            Role::ComboBox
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
        let at = local_hit(&ctx, pos).at()?;
        if self
            .clear
            .as_ref()
            .is_some_and(|clear| !clear.contains(&at.x))
        {
            return None;
        }
        find_widget_under_pointer(self, ctx, pos)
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
            | NodeLayout::Stack
            | NodeLayout::Stage(_) => CursorShape::None,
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
        if !self.transform.is_invertible() {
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
        if self.leaf_holds {
            self.leaf_input(ctx, event, input, hit);
            return;
        }
        if self.leaf_input(ctx, event, input, hit) || self.leaf_holds {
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
        if matches!(event, TextEvent::WindowFocusChange(false))
            && self.detent.as_mut().is_some_and(Detent::close)
        {
            ctx.resign_focus();
            ctx.request_render();
        }
        if let TextEvent::Keyboard(event) = event {
            self.route_text_input(
                ctx,
                Input::ModifiersChanged(portable_modifiers(event.modifiers)),
            );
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
        let scale: f32 = ctx.get_scale_factor().as_();
        let mut list = DrawListBuilder::default();
        paint_node_background(bounds, self.background, self.round, self.radius, &mut list);
        replay(&list.finish(), &mut VelloBackend::new(scene));
        if let Some(leaf) = self.layout.leaf() {
            leaf.paint(bounds, scale, scene);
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
        if matches!(event, Update::StashedChanged(true))
            && std::mem::take(&mut self.leaf_holds)
            && let Some(leaf) = self.layout.leaf()
        {
            let _ = leaf.input(
                Input::Pointer(PointerInput::cancel_every()),
                Hit::new(None, own_box(ctx.size())),
            );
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
        if matches!(event, Update::FocusChanged(false))
            && let Some(engine) = &self.engine
        {
            engine.clear_focus();
        }
        if matches!(event, Update::FocusChanged(false))
            && self.detent.as_mut().is_some_and(Detent::close)
        {
            ctx.request_render();
        }
    }
}

fn own_box(size: MasonrySize) -> Rect {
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
