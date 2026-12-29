use std::{cell::Cell, rc::Rc};

use kithara_platform::time::Duration;
use masonry::{
    accesskit::{Node as AccessNode, Role, Toggled},
    app::RenderRoot,
    core::{
        AccessCtx, BoxConstraints, ChildrenIds, CursorIcon, EventCtx, LayoutCtx, PaintCtx,
        PointerEvent, PropertiesMut, PropertiesRef, QueryCtx, RegisterCtx, UpdateCtx, Widget,
        WidgetId, WidgetRef, find_widget_under_pointer,
    },
    kurbo::{Affine, Point, Rect as MasonryRect},
    vello::Scene,
};
use num_traits::cast::AsPrimitive;
use tracing::{Span, trace_span};

use super::{
    MasonryControl, MasonryNode, Repaint, Size2, SizeLimits, TextMeasurer,
    custom::HostAction,
    mount::NodeLayout,
    node::{ButtonAccess, Node, own_box},
    picker::SharedPointer,
    shader::ShaderLeaf,
    vis::VisLeaf,
};
use crate::{
    backends::{VelloBackend, VelloImageBackend},
    draw::{DrawList, DrawListBuilder, Image, Pt, Rect, Rgba, Transform, replay},
    hosts::{
        layer::{HostLayer, WindowLayerProgram},
        solve::{Length, Size},
    },
    interact::{
        CursorShape, Hit, Input, Outcome, PointerInput, PointerOwnership, PointerPhase,
        masonry::{cursor_icon, pointer_button, pointer_info, portable_pointer_id},
    },
    masonry::{
        external::ExternalImageDeclaration,
        shader::ShaderDeclaration,
        widgets::{draw_rect, empty_layer_widget},
    },
    module::TextAlign,
    mount::label::text::host::text_x,
    render::{
        ArtFrame, CustomSkin, Published, ReadValue, WindowCommand, custom::CustomWidget,
        document::Ctx,
    },
    shaping::TextContext,
    skin::{ColorRole, TextRoleSkin},
};

pub(crate) enum Leaf {
    Empty,
    Control(Box<dyn MasonryControl>),
    Text {
        align: TextAlign,
        content: String,
        role: TextRoleSkin,
        padding_x: f32,
        color: Rgba,
        /// The face this text shows while the flag it named reads true, beside
        /// the one it shows otherwise. Text that named no flag keeps none.
        lit: Option<TextFaces>,
        text: Box<TextContext>,
        /// The widest box the last layout offered, which is the room the text
        /// wraps in until the next one.
        room: f32,
    },
    Custom {
        widget: Box<dyn CustomWidget<Action = HostAction>>,
        /// What the skin this leaf was mounted under dresses its kind in.
        skin: CustomSkin,
        text: Box<TextContext>,
        /// The device pictures the last paint drew, each once, for the frame
        /// to hand the host that binds them.
        pictures: Vec<ExternalImageDeclaration>,
    },
    Shader(ShaderLeaf),
    Vis(VisLeaf),
}

impl<Action> MasonryNode<Action> {
    pub(crate) fn control_leaf(
        control: impl MasonryControl + 'static,
        declared: Size<Length>,
    ) -> Self {
        Self::document(
            NodeLayout::Leaf(Leaf::Control(Box::new(control))),
            declared,
            Vec::new(),
            false,
            None,
            None,
        )
    }

    pub(crate) fn empty(declared: Size<Length>) -> Self {
        Self::document(
            NodeLayout::Leaf(Leaf::Empty),
            declared,
            Vec::new(),
            false,
            None,
            None,
        )
    }
}

impl NodeLayout {
    pub(super) fn artwork(&self) -> Option<&ArtFrame> {
        let Self::Leaf(Leaf::Control(control)) = self else {
            return None;
        };
        control.artwork()
    }

    pub(super) fn clear_control_focus(&mut self) {
        if let Self::Leaf(Leaf::Control(control)) = self {
            control.clear_focus();
        }
    }
}

impl Node {
    pub(super) fn cancel_leaf(&mut self, ctx: &mut UpdateCtx<'_>) {
        if self.leaf_holds.take().is_some()
            && let Some(leaf) = self.layout.leaf()
            && let Some(action) = leaf
                .input(
                    Input::Pointer(PointerInput::cancel_every()),
                    Hit::new(None, own_box(ctx.size())),
                )
                .value()
        {
            ctx.submit_action::<HostAction>(action);
        }
    }

    pub(super) fn leaf_input(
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

    pub(super) fn leaf_text_input(&mut self, ctx: &mut EventCtx<'_>, input: Input<'_>) -> bool {
        let Some(leaf) = self.layout.leaf() else {
            return false;
        };
        if matches!(leaf, Leaf::Custom { .. }) && !ctx.is_focus_target() {
            return false;
        }
        let size = ctx.size();
        let outcome = leaf.input(input, Hit::new(None, own_box(size)));
        if !matches!(leaf.repaint(), Repaint::None) {
            ctx.request_anim_frame();
            ctx.request_render();
        }
        if outcome.ownership() == PointerOwnership::Release {
            self.release_leaf(ctx);
        }
        let captured = outcome.is_captured();
        if let Some(action) = outcome.value() {
            ctx.request_paint_only();
            ctx.request_accessibility_update();
            ctx.submit_action::<HostAction>(action);
        }
        if captured {
            ctx.request_accessibility_update();
            ctx.set_handled();
        }
        captured
    }

    /// A pose with no inverse leaves no point of this node's picture under
    /// the pointer, so the leaf is handed none. A gesture it was holding ends
    /// as cancelled, the one thing it can still be told truthfully.
    pub(super) fn refuse_pointer(&mut self, ctx: &mut EventCtx<'_>, event: &PointerEvent) {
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

    /// Filter foreign terminal events before Masonry releases native capture.
    pub(crate) fn rejects_pointer(root: &RenderRoot, event: &PointerEvent) -> bool {
        let input = match event {
            PointerEvent::Down(button) | PointerEvent::Up(button) => PointerInput::new(
                portable_pointer_id(event),
                button.button.map(pointer_button),
                if matches!(event, PointerEvent::Down(_)) {
                    PointerPhase::Down
                } else {
                    PointerPhase::Up
                },
                None,
                button.state.count,
            ),
            PointerEvent::Cancel(_) => PointerInput::new(
                portable_pointer_id(event),
                None,
                PointerPhase::Cancel,
                None,
                0,
            ),
            _ => return false,
        };
        root.pointer_capture_target()
            .and_then(|id| root.get_widget(id))
            .and_then(|widget| widget.downcast::<Self>())
            .filter(|node| matches!(node.layout, NodeLayout::Leaf(Leaf::Custom { .. })))
            .and_then(|node| node.leaf_holds)
            .is_some_and(|press| !press.owns(input))
    }

    fn release_leaf(&mut self, ctx: &mut EventCtx<'_>) {
        if self.leaf_holds.take().is_some() {
            ctx.release_pointer();
        }
    }
}

impl Leaf {
    pub(crate) fn accepts_input(&self) -> bool {
        if let Self::Control(control) = self {
            return control.accepts_input();
        }
        matches!(self, Self::Custom { .. })
    }

    pub(crate) fn accepts_text_input(&self) -> bool {
        matches!(self, Self::Custom { widget, .. } if widget.accepts_text_input())
    }

    pub(crate) fn added(&self, ctx: &mut UpdateCtx<'_>) {
        if matches!(self.repaint(), Repaint::NextFrame | Repaint::Continuous) {
            ctx.request_anim_frame();
        }
    }

    pub(crate) fn animate(&self, ctx: &mut UpdateCtx<'_>, repaint: Repaint) {
        if repaint != Repaint::None {
            ctx.request_render();
        }
        if self.repaint() == Repaint::Continuous {
            ctx.request_anim_frame();
        }
    }

    pub(crate) fn cursor(&self, hit: &Hit) -> CursorShape {
        match self {
            Self::Control(control) => control.cursor(hit),
            Self::Empty
            | Self::Text { .. }
            | Self::Custom { .. }
            | Self::Shader(_)
            | Self::Vis(_) => CursorShape::None,
        }
    }

    pub(crate) fn describe(&self, node: &mut AccessNode) {
        if let Self::Control(control) = self {
            control.describe(node);
        }
    }

    pub(crate) fn external_images(&self) -> &[ExternalImageDeclaration] {
        if let Self::Custom { pictures, .. } = self {
            pictures
        } else {
            &[]
        }
    }

    pub(crate) fn frame(&mut self, elapsed: Duration) -> Option<HostAction> {
        match self {
            Self::Custom { widget, .. } => widget.frame(elapsed),
            Self::Empty | Self::Control(_) | Self::Text { .. } | Self::Shader(_) | Self::Vis(_) => {
                None
            }
        }
    }

    pub(crate) fn hover(&mut self, hovered: bool) -> bool {
        match self {
            Self::Control(control) => control.hover(hovered),
            Self::Custom { .. }
            | Self::Empty
            | Self::Text { .. }
            | Self::Shader(_)
            | Self::Vis(_) => false,
        }
    }

    #[cfg(feature = "capture")]
    pub(crate) const fn ink(&self) -> Option<Rgba> {
        match self {
            Self::Text { color, .. } => Some(*color),
            Self::Control(_)
            | Self::Custom { .. }
            | Self::Empty
            | Self::Shader(_)
            | Self::Vis(_) => None,
        }
    }

    pub(crate) fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<HostAction> {
        match self {
            Self::Control(control) => control.input(input, &hit),
            Self::Custom { widget, .. } => widget.input(input, hit),
            Self::Empty | Self::Text { .. } | Self::Shader(_) | Self::Vis(_) => Outcome::IGNORED,
        }
    }

    /// Shows the face the flag now reads for, answering whether the picture
    /// changed.
    pub(crate) fn light(&mut self, on: bool) -> bool {
        let Self::Text {
            role, color, lit, ..
        } = self
        else {
            return false;
        };
        lit.is_some_and(|faces| {
            let face = if on { faces.lit } else { faces.idle };
            let moved = face.color != *color;
            *role = face.role;
            *color = face.color;
            moved
        })
    }

    pub(crate) fn measure(&mut self, limits: crate::hosts::solve::Limits) -> Size {
        match self {
            Self::Empty | Self::Shader(_) | Self::Vis(_) => Size::ZERO,
            Self::Control(control) => control.measure(),
            Self::Text {
                content,
                role,
                padding_x,
                text,
                room,
                ..
            } => {
                *room = limits.max().width;
                if content.is_empty() {
                    return Size::ZERO;
                }
                let (width, height) =
                    role.measure(text, content, (*room - *padding_x * 2.0).max(0.0));
                Size::new(width + *padding_x * 2.0, height)
            }
            Self::Custom { widget, text, .. } => {
                let mut text = TextMeasurer::new(text);
                let size = widget.measure(
                    &mut text,
                    SizeLimits::new(
                        Size2::new(limits.min().width, limits.min().height),
                        Size2::new(limits.max().width, limits.max().height),
                    ),
                );
                Size::new(size.w, size.h)
            }
        }
    }

    /// Draws in the leaf's own box. Every enclosing object's pose is the
    /// node's Masonry transform, which moves this picture and the region that
    /// answers the pointer as one.
    pub(crate) fn paint(&mut self, bounds: Rect, scale: f32, scene: &mut Scene) {
        if let Self::Control(control) = self {
            replay(
                &control.draw_list_at(bounds, scale),
                &mut VelloBackend::new(scene),
            );
            return;
        }
        let mut list = DrawListBuilder::default();
        match self {
            Self::Empty | Self::Control(_) | Self::Vis(_) => {}
            Self::Shader(shader) => shader.paint(bounds, scene),
            Self::Text {
                align,
                content,
                role,
                padding_x,
                color,
                text,
                ..
            } => {
                if !content.is_empty() {
                    let max_width = (bounds.w - *padding_x * 2.0).max(0.0);
                    let (content, run) = role.fit(text, content, max_width);
                    list.text(
                        &run,
                        &content,
                        Transform::translate(Pt {
                            x: text_x(*align, bounds, run.width(), *padding_x),
                            y: (bounds.h - run.height()) / 2.0,
                        }),
                        *color,
                    );
                }
            }
            Self::Custom {
                widget, skin, text, ..
            } => {
                widget.paint(&mut list, &mut TextMeasurer::new(text), bounds, skin);
            }
        }
        let list = list.finish();
        if let Self::Custom {
            widget, pictures, ..
        } = self
        {
            pictures.clear();
            let lookup = |image: &Image| {
                widget
                    .external_image(image.id())
                    .filter(|declaration| declaration.image() == image)
                    .inspect(|&declaration| {
                        if !pictures.contains(declaration) {
                            pictures.push(declaration.clone());
                        }
                    })
                    .map(ExternalImageDeclaration::image_data)
            };
            replay(&list, &mut VelloImageBackend::new(scene, lookup));
        } else {
            replay(&list, &mut VelloBackend::new(scene));
        }
    }

    pub(crate) fn reads_pointer(&self) -> bool {
        matches!(self, Self::Control(control) if control.reads_pointer())
    }

    pub(crate) fn refresh(&mut self, ctx: Ctx<'_, '_>) -> bool {
        match self {
            Self::Control(control) => control.refresh(ctx),
            Self::Shader(shader) => shader.refresh(ctx),
            Self::Vis(vis) => vis.refresh(ctx),
            Self::Custom { .. } | Self::Empty | Self::Text { .. } => false,
        }
    }

    pub(crate) fn repaint(&self) -> Repaint {
        if matches!(self, Self::Vis(_)) {
            return Repaint::Continuous;
        }
        if let Self::Control(control) = self {
            return control.repaint();
        }
        let Self::Custom { widget, .. } = self else {
            return Repaint::default();
        };
        widget.repaint()
    }

    /// Takes what this leaf's endpoint now reads. This is the one way a mounted
    /// leaf learns a new value without the tree being rebuilt around it.
    pub(crate) fn set_read(&mut self, value: &ReadValue<'_>) -> bool {
        match self {
            Self::Control(control) => control.set_read(value),
            Self::Text { content, role, .. } => match value {
                ReadValue::Text(text) => {
                    let cased = role.cased(text);
                    *cased != **content && {
                        *content = cased.into_owned();
                        true
                    }
                }
                _ => false,
            },
            Self::Custom { .. } | Self::Empty | Self::Shader(_) | Self::Vis(_) => false,
        }
    }

    pub(crate) fn shader_declaration(&self) -> Option<ShaderDeclaration> {
        let Self::Shader(shader) = self else {
            return None;
        };
        shader.declaration()
    }

    /// The size this leaf takes after a live read: measured text for text
    /// leaves, or the control's intrinsic size for mounted controls.
    pub(crate) fn text_size(&mut self) -> Option<Size> {
        match self {
            Self::Text { room, .. } => {
                let room = *room;
                Some(self.measure(crate::hosts::solve::Limits::new(
                    Size::ZERO,
                    Size::new(room, f32::INFINITY),
                )))
            }
            Self::Control(control) => Some(control.measure()),
            _ => None,
        }
    }

    pub(crate) fn tint_text(
        &mut self,
        token: ColorRole,
        rgba: Rgba,
        on: bool,
        active_uses_base: bool,
    ) -> bool {
        let Self::Text {
            role, color, lit, ..
        } = self
        else {
            return false;
        };
        if let Some(faces) = lit {
            faces.idle.role.color = token;
            faces.idle.color = rgba;
            if active_uses_base {
                faces.lit.role.color = token;
                faces.lit.color = rgba;
            }
            return self.light(on);
        }
        role.color = token;
        std::mem::replace(color, rgba) != rgba
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TextFace {
    pub(crate) color: Rgba,
    pub(crate) role: TextRoleSkin,
}

#[derive(Clone, Copy)]
pub(crate) struct TextFaces {
    pub(crate) idle: TextFace,
    pub(crate) lit: TextFace,
}

pub(super) fn replay_and_append(
    scratch: &mut Scene,
    scene: &mut Scene,
    list: &DrawList,
    bounds: Rect,
    map: Affine,
) {
    scratch.reset();
    replay(list, &mut VelloBackend::new(scratch));
    scene.append(
        scratch,
        Some(map * Affine::translate((f64::from(bounds.x), f64::from(bounds.y)))),
    );
}

pub(crate) struct WindowLeafLayer<Program>
where
    Program: WindowLayerProgram,
{
    program: Program,
    owner: WidgetId,
    geometry: Rc<Cell<MasonryRect>>,
    map_event: Rc<dyn Fn(Published) -> HostAction>,
    pointer: SharedPointer,
    /// Encoding buffer the paint pass refills instead of allocating a new one
    /// per frame. `Scene::reset` keeps the capacity the widget has already
    /// grown into, so a steady interface stops asking the heap for anything.
    scratch: Scene,
    state: Program::State,
}

impl<Program> WindowLeafLayer<Program>
where
    Program: WindowLayerProgram,
{
    pub(crate) fn new(
        program: Program,
        owner: WidgetId,
        geometry: Rc<Cell<MasonryRect>>,
        pointer: SharedPointer,
        map_event: Rc<dyn Fn(Published) -> HostAction>,
    ) -> Self {
        Self {
            geometry,
            owner,
            map_event,
            pointer,
            program,
            scratch: Scene::new(),
            state: Program::State::default(),
        }
    }

    fn input(event: &PointerEvent) -> Option<Input<'static>> {
        let (phase, button, at, clicks) = match event {
            PointerEvent::Down(event) => (
                PointerPhase::Down,
                event.button.map(pointer_button),
                Some(event.state.logical_position()),
                event.state.count,
            ),
            PointerEvent::Move(event) => (
                PointerPhase::Move,
                None,
                Some(event.current.logical_position()),
                event.current.count,
            ),
            PointerEvent::Up(event) => (
                PointerPhase::Up,
                event.button.map(pointer_button),
                Some(event.state.logical_position()),
                event.state.count,
            ),
            PointerEvent::Leave(_) => (PointerPhase::Leave, None, None, 0),
            PointerEvent::Cancel(_) => (PointerPhase::Cancel, None, None, 0),
            PointerEvent::Enter(_) | PointerEvent::Scroll(_) | PointerEvent::Gesture(_) => {
                return None;
            }
        };
        let at = at.map(|point| Pt {
            x: point.x.as_(),
            y: point.y.as_(),
        });
        Some(Input::Pointer(PointerInput::new(
            portable_pointer_id(event),
            button,
            phase,
            at,
            clicks,
        )))
    }

    /// What this leaf draws and routes over the box its anchor published, or
    /// nothing at all while the anchor has no box.
    ///
    /// A window layer is its own root, so Masonry never stashes it. The
    /// anchor box is the only signal of whether its branch is on screen.
    /// A branch that is stashed or never laid out leaves an empty box.
    /// Passing one to a program draws at the window origin instead of
    /// hiding.
    fn layer(&self, paint: bool) -> HostLayer<WindowCommand> {
        let bounds = draw_rect(self.geometry.get());
        if bounds.w <= 0.0 || bounds.h <= 0.0 {
            return HostLayer::new(bounds, DrawList::default(), Vec::new());
        }
        if paint {
            self.program.layer(&self.state, bounds, self.location())
        } else {
            self.program.hit_layer(&self.state, bounds)
        }
    }

    fn location(&self) -> Option<Pt> {
        self.pointer.get()?.over(self.owner)
    }
}

impl<Program> Widget for WindowLeafLayer<Program>
where
    Program: WindowLayerProgram + 'static,
{
    type Action = HostAction;

    fn find_widget_under_pointer<'ctx>(
        &'ctx self,
        ctx: QueryCtx<'ctx>,
        pos: Point,
    ) -> Option<WidgetRef<'ctx, dyn Widget>> {
        self.layer(false)
            .action_at(self.location())
            .and_then(|_| find_widget_under_pointer(self, ctx, pos))
    }

    fn get_cursor(&self, _ctx: &QueryCtx<'_>, _pos: Point) -> CursorIcon {
        cursor_icon(self.layer(false).cursor_at(self.location()))
    }

    fn make_trace_span(&self, id: WidgetId) -> Span {
        trace_span!("KitharaWindowLeafLayer", id = id.trace())
    }

    fn on_pointer_event(
        &mut self,
        ctx: &mut EventCtx<'_>,
        _props: &mut PropertiesMut<'_>,
        event: &PointerEvent,
    ) {
        let Some(input) = Self::input(event) else {
            return;
        };
        let retained = ctx.is_pointer_capture_target();
        let layer = self.layer(false);
        let point = match input {
            Input::Pointer(pointer) if retained => pointer.at,
            _ => self.location(),
        };
        let (outcome, redraw) = self.program.update(&mut self.state, input, &layer, point);
        if redraw {
            ctx.request_render();
        }
        match outcome.ownership() {
            PointerOwnership::Claim if matches!(event, PointerEvent::Down(_)) => {
                ctx.capture_pointer();
            }
            PointerOwnership::Release if ctx.is_pointer_capture_target() => ctx.release_pointer(),
            PointerOwnership::Unchanged | PointerOwnership::Claim | PointerOwnership::Release => {}
        }
        if let Some(command) = outcome.value() {
            ctx.submit_action::<HostAction>((self.map_event)(Published::window(command)));
        }
        if outcome.is_captured() || retained {
            ctx.set_handled();
        }
    }

    fn paint(&mut self, _ctx: &mut PaintCtx<'_>, _props: &PropertiesRef<'_>, scene: &mut Scene) {
        let layer = self.layer(true);
        if layer.draw().commands().is_empty() {
            return;
        }
        let bounds = layer.bounds();
        replay_and_append(
            &mut self.scratch,
            scene,
            layer.draw(),
            bounds,
            Affine::IDENTITY,
        );
    }

    empty_layer_widget!(Role::GenericContainer);
}

pub(crate) struct DragProgram;

impl WindowLayerProgram for DragProgram {
    type State = ();

    fn layer(&self, _state: &(), bounds: Rect, _pointer: Option<Pt>) -> HostLayer<WindowCommand> {
        HostLayer::new(
            bounds,
            DrawList::default(),
            vec![crate::hosts::layer::LayerHit::new(
                bounds,
                CursorShape::None,
                WindowCommand::Drag,
            )],
        )
    }
}

pub(super) fn describe(
    node: &mut AccessNode,
    layout: &NodeLayout,
    button: Option<&ButtonAccess>,
    hint: Option<&str>,
    focused: bool,
) {
    if let NodeLayout::Leaf(leaf) = layout {
        leaf.describe(node);
    }
    if let NodeLayout::Leaf(Leaf::Control(control)) = layout
        && let Some(frame) = control.artwork()
    {
        let focus = if focused {
            control.focused_item()
        } else {
            None
        };
        if let Some(label) = frame.label(focus.or(frame.active).unwrap_or(0)) {
            node.set_label(label);
        }
        if frame.disabled {
            node.set_disabled();
        }
    }
    if let Some(button) = button {
        node.set_role(Role::Button);
        node.set_label(button.name.as_str());
        if let Some(pressed) = button.pressed {
            node.set_toggled(Toggled::from(pressed));
        }
    }
    if let Some(hint) = hint {
        if node.role() == Role::Slider && node.label().is_none() {
            node.set_label(hint);
        }
        node.set_tooltip(hint);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Leaf, text_x};
    use crate::{
        atoms::{painter::Labelled, tab::TabLarge, toggle::Binary},
        builtin,
        draw::{DrawBuffers, Rect},
        hosts::solve::{Limits, Size},
        masonry::retained::Painted,
        module::{TabSide, TextAlign},
    };

    #[kithara::test]
    fn document_text_alignment_uses_the_leaf_width() {
        let bounds = Rect {
            h: 40.0,
            w: 28.0,
            x: 3.0,
            y: 5.0,
        };

        assert_eq!(text_x(TextAlign::Start, bounds, 8.0, 2.0), 5.0);
        assert_eq!(text_x(TextAlign::Center, bounds, 8.0, 2.0), 13.0);
        assert_eq!(text_x(TextAlign::End, bounds, 8.0, 2.0), 21.0);
    }

    /// The retained host must give a control the width it measures for
    /// itself. Only a tab needs this today because other controls use
    /// `Fixed`, `Fill`, or a share. An intrinsic runs only under `Shrink`,
    /// so returning zero would look right until the first tab mounted.
    #[kithara::test]
    fn a_mounted_tab_measures_its_own_word() {
        let skin = builtin::skin();
        let mut leaf = Leaf::Control(Box::new(Painted::pooled(
            TabLarge::new(TabSide::Top, skin),
            Labelled {
                active: true,
                label: "DECK MICRO".to_owned(),
            },
            skin,
            &DrawBuffers::default(),
        )));

        let measured = leaf.measure(Limits::new(Size::ZERO, Size::new(320.0, 80.0)));

        assert!(
            (measured.width - 94.0).abs() < 0.001,
            "iced gave this label and skin 94 px; the retained host measured {}",
            measured.width
        );
        assert_eq!(measured.height, skin.tab_large.height);
    }

    /// A painter with no opinion leaves both axes to the row, which is what the
    /// leaf answered for every control before it could ask one.
    #[kithara::test]
    fn a_painter_that_does_not_measure_leaves_the_box_to_the_row() {
        let skin = builtin::skin();
        let mut leaf = Leaf::Control(Box::new(Painted::pooled(
            Binary::toggle(skin),
            false,
            skin,
            &DrawBuffers::default(),
        )));

        assert_eq!(
            leaf.measure(Limits::new(Size::ZERO, Size::new(320.0, 80.0))),
            Size::ZERO
        );
    }
}
