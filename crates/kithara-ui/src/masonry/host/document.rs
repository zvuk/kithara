use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};

use masonry::core::{NewWidget, Widget, WidgetId};

use super::super::retained::{
    CustomWidget, MasonryNode,
    controls::Painted,
    custom::{HostAction, MappedCustom},
    flex::{ChildLayout, Flex},
    leaf::{Leaf, TextFace, TextFaces, WindowLeafLayer},
    mount::{Cx, Design, NodeLayout, Viewport, alignment, pointer_owner},
    node::{Detent, Face, Faces, Node},
    picker::SharedPointer,
    popover::{PopoverLayer, PopoverState, SurfaceKind},
};
use crate::{
    atoms::picture::illustrated::Illustrated,
    draw::Transform,
    engine::Presses,
    expand::{Binding, ColorSpec, ControlSpec, ExpandedNode},
    hosts::{
        controls::{PainterLength, declared_box},
        event::control_event,
        hosted::{HostedControlPlan, Resolving},
        scroll::{Bar, Window},
        solve::{self, Alignment, Length, Padding, Size, declared},
        surface::entry_value,
        window::DragGhost,
    },
    ids::InternId,
    layout::{Axis, FrameSides, GeometryError},
    masonry::{
        context::{ContextMenuHost, ContextMenuLayer},
        refresh,
        widgets::{
            built::{BlockState, ColorTarget, LayerParts},
            modal::ModalLayer,
            shader::ShaderLeaf,
            spot::{Grip, Spot},
            vis::VisLeaf,
            window_layer::WindowLayer,
        },
    },
    module::{HitRegion, MeasureAxis, TabSide, TextStyle},
    mount::label::text::host::Text,
    render::{
        ArtFrame, ControlAction, InputOwner, Published, ReadValue, Reads, Skin,
        custom::AxisValue,
        document::{
            About, Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover,
            SplitMount, StageMount,
        },
        geometry::AreaKind,
    },
    shaping::TextContext,
    size::SizeSpec,
    skin::ColorRole,
};

type Windows = BTreeMap<String, Rc<RefCell<Window>>>;

/// Mounts the toolkit-neutral document fold into a retained Masonry widget tree.
pub struct MasonryHost<'a, Action = Published> {
    pub(crate) skin: &'a Skin,
    pub(crate) ctx: Ctx<'a, 'a>,
    pub(crate) map_event: Rc<dyn Fn(Published) -> HostAction>,
    custom: BTreeMap<String, Box<dyn CustomWidget<Action = HostAction>>>,
    pub(super) state: MasonryState,
    action: std::marker::PhantomData<fn() -> Action>,
}

/// Retained host state shared across Masonry document rebuilds.
#[derive(Clone, Default)]
pub struct MasonryState {
    pub(super) axes: Rc<RefCell<BTreeMap<String, [AxisValue; 2]>>>,
    hinted: Rc<RefCell<Vec<WidgetId>>>,
    pub(super) paths: Rc<RefCell<BTreeMap<String, Vec<WidgetId>>>>,
    placed: Rc<RefCell<Vec<(AreaKind, WidgetId)>>>,
    popovers: Rc<RefCell<BTreeMap<String, Rc<PopoverState>>>>,
    windows: Rc<RefCell<Windows>>,
    pointer: SharedPointer,
    pub(crate) context: ContextMenuHost,
}

impl MasonryState {
    pub(crate) fn for_remount(&self) -> Self {
        let windows = self
            .windows
            .borrow()
            .iter()
            .map(|(path, window)| {
                (
                    path.clone(),
                    Rc::new(RefCell::new(window.borrow().for_remount())),
                )
            })
            .collect();
        Self {
            windows: Rc::new(RefCell::new(windows)),
            pointer: Rc::new(Cell::new(self.pointer.get())),
            context: self.context.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn hinted(&self) -> Vec<WidgetId> {
        self.hinted.borrow().clone()
    }

    pub(crate) fn placed(&self) -> Vec<(AreaKind, WidgetId)> {
        self.placed.borrow().clone()
    }

    fn popover(&self, path: &str, open: bool, kind: SurfaceKind) -> Rc<PopoverState> {
        let mut popovers = self.popovers.borrow_mut();
        let state = Rc::clone(
            popovers
                .entry(path.to_owned())
                .or_insert_with(|| Rc::new(PopoverState::new(kind))),
        );
        state.latch(open);
        state
    }

    pub(crate) fn tag_hint(&self, id: WidgetId) {
        self.hinted.borrow_mut().push(id);
    }

    pub(crate) fn tag_placed(&self, kind: AreaKind, id: WidgetId) {
        self.placed.borrow_mut().push((kind, id));
    }

    /// Reuse the scroll offset across rebuilds and release the old gesture.
    pub(crate) fn scroll_offset(&self, path: &str) -> f32 {
        self.windows
            .borrow()
            .get(path)
            .map_or(0.0, |w| w.borrow().offset())
    }

    fn window(&self, path: &str) -> Rc<RefCell<Window>> {
        let window = Rc::clone(
            self.windows
                .borrow_mut()
                .entry(path.to_owned())
                .or_insert_with(|| Rc::new(RefCell::new(Window::new()))),
        );
        window.borrow_mut().let_go();
        window
    }

    delegate::delegate! {
        to self.paths.borrow() {
            #[expr($?.last().copied())]
            #[call(get)]
            pub(crate) fn widget_id(&self, path: &str) -> Option<WidgetId>;
            /// Adaptive branches can share a path. Return all matches in mount order.
            #[expr($.cloned().unwrap_or_default())]
            #[call(get)]
            pub(crate) fn widget_ids(&self, path: &str) -> Vec<WidgetId>;
        }
    }
}

impl<Action> MasonryHost<'_, Action> {
    /// Reuses retained state, replacing the previous tree's path registrations.
    #[must_use]
    pub fn with_state(mut self, state: MasonryState) -> Self {
        state.hinted.borrow_mut().clear();
        state.paths.borrow_mut().clear();
        state.placed.borrow_mut().clear();
        self.state = state;
        self
    }
}

impl<'a> MasonryHost<'a, Published> {
    #[must_use]
    pub fn new(ctx: Ctx<'a, 'a>, skin: &'a Skin) -> Self {
        Self::map_actions(ctx, skin, |event| event)
    }
}

impl<'a, Action> MasonryHost<'a, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    /// Creates a host that maps built-in document events into one app action.
    #[must_use]
    pub fn map_actions<Map>(ctx: Ctx<'a, 'a>, skin: &'a Skin, map: Map) -> Self
    where
        Map: Fn(Published) -> Action + 'static,
    {
        Self {
            ctx,
            skin,
            custom: BTreeMap::new(),
            map_event: Rc::new(move |event| HostAction::new(map(event))),
            state: MasonryState::default(),
            action: std::marker::PhantomData,
        }
    }

    /// Installs custom content at one resolved document control path.
    #[must_use]
    pub fn with_custom<Path, Widget, Map>(mut self, path: Path, widget: Widget, map: Map) -> Self
    where
        Path: Into<String>,
        Widget: CustomWidget,
        Map: Fn(Widget::Action) -> Action + 'static,
    {
        self.custom.insert(
            path.into(),
            Box::new(MappedCustom::new(widget, move |action| {
                HostAction::new(map(action))
            })),
        );
        self
    }
}

impl<Action> MasonryHost<'_, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    pub(crate) fn add_window_layer<Program>(
        &self,
        output: &mut MasonryNode<Action>,
        program: Program,
    ) where
        Program: crate::hosts::layer::WindowLayerProgram + 'static,
    {
        let pointer = Rc::clone(&self.state.pointer);
        let layer = WindowLeafLayer::new(
            program,
            output.widget_id(),
            output.geometry(),
            Rc::clone(&pointer),
            Rc::clone(&self.map_event),
        );
        output.add_layer(NewWidget::new(layer).erased());
        output.set_window_pointer(pointer);
    }

    /// Keep hidden children mounted so visibility changes need no rebuild.
    fn block(
        &self,
        binding: Option<Binding>,
        child: &mut MasonryNode<Action>,
    ) -> Option<Rc<BlockState>> {
        let binding = binding?;
        let state = Rc::new(BlockState::default());
        state.latch(self.ctx.flag(Some(&binding)));
        child.hidden_by(binding, &state);
        Some(state)
    }

    fn control_action(&self, path: String, action: ControlAction) -> Box<dyn Fn() -> HostAction> {
        self.event(move || control_event(&path, action.clone()))
    }

    pub(crate) fn event(
        &self,
        event: impl Fn() -> Published + 'static,
    ) -> Box<dyn Fn() -> HostAction> {
        let map = Rc::clone(&self.map_event);
        Box::new(move || map(event()))
    }

    fn fit_window(
        &self,
        mut content: MasonryNode<Action>,
        resize_edges: bool,
    ) -> MasonryNode<Action> {
        if let Some(viewport) = self.ctx.ui.viewport {
            content = MasonryNode::document(
                NodeLayout::Design(Design {
                    viewport,
                    fit: None,
                }),
                Size::new(Length::Fill, Length::Fill),
                vec![content],
                false,
                None,
                None,
            );
        }
        let menu = NewWidget::new(ContextMenuLayer::new(self.state.context.clone(), self.skin));
        self.state.context.layer.set(Some(menu.id()));
        content.add_layer(menu.erased());
        let drops = content.drops();
        if !resize_edges && !drops {
            return content;
        }
        let ghost = drops.then(|| DragGhost::new(None, self.skin));
        let pointer = Rc::clone(&self.state.pointer);
        let layer = WindowLayer::new(
            ghost,
            resize_edges,
            Rc::clone(&pointer),
            Rc::clone(&self.map_event),
            self.skin,
        );
        let layer = NewWidget::new(layer);
        let layer_id = layer.id();
        content.add_layer(layer.erased());
        content.set_window_layer(pointer, layer_id, drops);
        content
    }

    fn flow(
        &self,
        children: Vec<GroupMount<MasonryNode<Action>>>,
    ) -> (Vec<ChildLayout>, Vec<MasonryNode<Action>>) {
        let mut layouts: Vec<ChildLayout> = Vec::with_capacity(children.len());
        let mut nodes: Vec<MasonryNode<Action>> = Vec::with_capacity(children.len());
        for mut child in children {
            let block = self.block(child.block, &mut child.output);
            layouts.push(
                ChildLayout::natural(child.output.natural(), child.minimum, child.maximum)
                    .within(child.band)
                    .floating(child.floats)
                    .blocked(block),
            );
            nodes.push(child.output);
        }
        (layouts, nodes)
    }

    fn hang_surface(
        &self,
        output: &mut MasonryNode<Action>,
        (path, open, kind, flag): (InternId, bool, SurfaceKind, &Binding),
        content: MasonryNode<Action>,
        layer: impl FnOnce(NewWidget<Node>, Size<Length>, Rc<PopoverState>) -> NewWidget<dyn Widget>,
    ) {
        let route = self.ctx.ui.route(path).to_owned();
        let path = self.ctx.ui.resolve(path);
        let state = self.state.popover(path, open, kind);
        let (content, declared, layers, registrations, boxes, native, window) =
            LayerParts::from(content);
        self.state.tag_path(path, content.id());
        let map = Rc::clone(&self.map_event);
        let dismiss = Rc::new(move || map(control_event(&route, ControlAction::Activate)));
        let layer = layer(content, declared, Rc::clone(&state));
        let held = registrations
            .engines
            .iter()
            .map(|engine| engine.item.owner())
            .collect();
        output.add_popover(
            layer.id(),
            flag,
            state,
            dismiss,
            held,
            self.ctx.ui.views().routes.clone(),
        );
        output.append_layers(layers);
        output.append_registrations(registrations);
        output.append_floating(boxes);
        output.append_native(native);
        if let Some(window) = window {
            output.set_window_tracker(window);
        }
        output.add_layer(layer);
    }

    fn mount_group(
        &self,
        group: Group<'_>,
        children: Vec<GroupMount<MasonryNode<Action>>>,
    ) -> MasonryNode<Action> {
        let size = group.size().unwrap_or(SizeSpec::FILL);
        let (layouts, nodes) = self.flow(children);
        let alpha = group.background_alpha().unwrap_or(1.0);
        let face = |background: Option<ColorRole>, frame_color: ColorRole| Face {
            background: background.map(|role| {
                let mut color = self.skin.rgba(role);
                color.a = alpha;
                color
            }),
            frame: group
                .frame()
                .map(|sides| (sides, self.skin.rgba(frame_color), group.frame_width())),
        };
        let idle = face(group.background(), group.frame_color());
        let lit = group
            .lit()
            .map(|lit| (lit.flag(), face(lit.background(), lit.frame_color())));
        let shown = lit
            .as_ref()
            .is_some_and(|(flag, _)| self.ctx.flag(Some(flag)));
        let Face { background, frame } = lit
            .as_ref()
            .filter(|_| shown)
            .map_or(idle, |(_, face)| *face);
        let mut output = MasonryNode::document(
            NodeLayout::Flex(
                Flex::new(
                    group.axis(),
                    solve::length(size.w),
                    solve::length(size.h),
                    Padding {
                        top: group.padding_y(),
                        right: group.padding_x(),
                        bottom: group.padding_y(),
                        left: group.padding_x(),
                    },
                    group.gap(),
                    alignment(group.alignment()),
                    layouts,
                )
                .measure(group.measure()),
            ),
            declared(size),
            nodes,
            true,
            background,
            frame,
        )
        .rounded(group.round(), self.skin.chrome.frame.radius);
        if let Some(surface) = group.surface() {
            let path = self.ctx.ui.route(surface.path);
            output.add_engine_control(HostedControlPlan::native(path), true);
            output.set_detent(Detent::new(
                path.to_owned(),
                Rc::clone(&self.map_event),
                surface
                    .entry
                    .as_ref()
                    .map(|entry| (entry_value(self.ctx, entry), self.skin.clone())),
            ));
            if let Some(entry) = &surface.entry {
                output.watch(entry);
            }
        } else if alpha > 0.0 {
            if idle.background.is_some() {
                output.add_engine_control(HostedControlPlan::native(""), true);
            } else if lit.is_some_and(|(_, face)| face.background.is_some()) {
                output.add_active_background(shown);
            }
        }
        if let Some((flag, lit)) = lit {
            let faces = Faces { idle, lit };
            if let Some(source @ ColorSpec::FromRead { .. }) =
                group.lit().and_then(|lit| lit.background_source())
            {
                output.set_faces(faces);
                output.watch_color(
                    source,
                    Some(flag),
                    self.skin,
                    ColorTarget::ActiveBackground { alpha },
                );
            } else {
                output.lights(flag.clone(), Some(faces));
            }
        }
        output
    }

    /// Install a click gesture only on a leaf that owns input.
    pub(crate) fn owned<Control>(
        &self,
        control: Control,
        owner: InputOwner,
        path: &str,
        interactive: impl FnOnce(Control, String, Rc<dyn Fn(Published) -> HostAction>) -> Control,
    ) -> Control {
        match owner {
            InputOwner::Leaf => interactive(control, path.to_owned(), Rc::clone(&self.map_event)),
            InputOwner::Engine => control,
        }
    }

    fn place(&self, node: &mut MasonryNode<Action>, id: InternId, pose: Transform, path: &str) {
        node.record(self.ctx, path);
        node.place(pose);
        if self.ctx.ui.driven {
            node.watch_placement(id);
        }
        self.state.tag_path(path, node.widget_id());
    }

    pub(crate) fn previous_axes(&self, path: &str) -> Option<[AxisValue; 2]> {
        self.state.axes.borrow().get(path).copied()
    }

    pub(crate) fn shader_leaf(
        &self,
        spec: crate::shader::ShaderSpec,
        path: String,
        declared: Size<Length>,
    ) -> MasonryNode<Action> {
        MasonryNode::document(
            NodeLayout::Leaf(Leaf::Shader(ShaderLeaf::new(spec, path, self.ctx))),
            declared,
            Vec::new(),
            false,
            None,
            None,
        )
    }

    /// Retain the text style so the host can read it on refresh.
    pub(crate) fn text_leaf(
        &self,
        spec: &Text<'_>,
        content: &str,
        skin: &Skin,
        declared: Size<Length>,
    ) -> MasonryNode<Action> {
        let style = spec.style;
        let base_color = self.ctx.color_role(spec.color);
        let face = |active| {
            let role = skin
                .text_role(style, base_color, spec.active_color, active)
                .faced(spec.font, spec.weight, spec.elide);
            let mut color = skin.rgba(role.color);
            if active && spec.hide_when_active {
                color.a = 0.0;
            }
            TextFace { color, role }
        };
        let idle = face(false);
        let lit = spec.active.map(|flag| (flag, face(true)));
        let shown = lit
            .as_ref()
            .is_some_and(|(flag, _)| self.ctx.flag(Some(flag)));
        let TextFace { role, color } = lit
            .as_ref()
            .filter(|_| shown)
            .map_or(idle, |(_, face)| *face);
        let padding_x = text_padding_x(style, skin);
        let content = role.cased(content).into_owned();
        let mut output = MasonryNode::document(
            NodeLayout::Leaf(Leaf::Text {
                content,
                role,
                padding_x,
                color,
                align: spec.align,
                lit: lit.map(|(_, lit)| TextFaces { idle, lit }),
                text: Box::new(TextContext::from(skin.text_resources.as_ref())),
                room: f32::INFINITY,
            }),
            declared,
            Vec::new(),
            false,
            None,
            None,
        );
        if let Some(source @ ColorSpec::FromRead { .. }) = spec.color {
            output.watch_color(
                source,
                spec.active,
                skin,
                ColorTarget::Text {
                    active_uses_base: spec.active_color.is_none() && !spec.hide_when_active,
                },
            );
        } else if let Some((flag, _)) = lit {
            output.lights(flag.clone(), None);
        }
        output
    }

    pub(crate) fn vis_leaf(
        &self,
        preset: Option<String>,
        value: Option<ReadValue<'_>>,
        declared: Size<Length>,
    ) -> MasonryNode<Action> {
        let mut leaf = MasonryNode::document(
            NodeLayout::Leaf(Leaf::Vis(VisLeaf::new(preset, value, self.ctx))),
            declared,
            Vec::new(),
            false,
            None,
            None,
        );
        leaf.register_vis();
        leaf
    }
}

impl<Action: std::fmt::Debug + Send + 'static> Host for MasonryHost<'_, Action> {
    type Output = MasonryNode<Action>;

    /// Hidden blocks can return without a rebuild.
    const MOUNTS_HIDDEN: bool = true;
    const TRANSFORMS_PRESS_CHILD: bool = true;

    fn composite(&mut self, id: InternId, count: usize) -> Option<(usize, Self::Output)> {
        let p = self.ctx.presentation?.stage(self.ctx.ui.resolve(id))?;
        Some((p.slot(count), MasonryNode::composite(&p)))
    }

    fn control(
        &mut self,
        path: InternId,
        spec: &ControlSpec,
        read: Option<&Binding>,
        owner: InputOwner,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output {
        let declared = declared_box(spec, size, self.skin);
        let route = self.ctx.ui.route(path);
        let path_id = path;
        let ctx = self.ctx;
        let path = ctx.ui.resolve(path);
        let rail = matches!(
            spec,
            ControlSpec::TabLarge {
                side: TabSide::Left,
                ..
            }
        );
        let sample = read.and_then(|binding| ctx.read(binding));
        let missing = rail && read.is_some() && !matches!(sample, Some(ReadValue::Bool(_)));
        let value = missing.then_some(ReadValue::Bool(false)).or(sample);
        let skin = self.skin.at(path);
        let plan = HostedControlPlan::resolved(
            route,
            spec,
            value,
            read,
            ctx.scope(read),
            Resolving { skin, ctx },
        );
        let owns_pointer = pointer_owner(owner, spec);
        let custom = self.custom.remove(path);
        let custom_installed = custom.is_some();
        let cx = Cx {
            value,
            declared,
            owner: owns_pointer,
            path: route,
            reading_path: path,
            plan: plan.as_ref(),
            read,
            skin,
        };
        let mut output = custom.map_or_else(
            || cx.mount(self, spec),
            |widget| self.installed(widget, path, declared),
        );
        self.place(&mut output, path_id, transform, path);
        if custom_installed {
            output.add_engine_control(HostedControlPlan::native(path), false);
            return output;
        }
        if matches!(
            spec,
            ControlSpec::Vis
                | ControlSpec::Search
                | ControlSpec::Table { .. }
                | ControlSpec::Tree { .. }
        ) {
            output.watch_snapshot();
        } else if let Some(read) = read
            && !matches!(spec, ControlSpec::Fader { .. })
        {
            output.watch(read);
        }
        if owns_pointer == InputOwner::Leaf {
            if let Some(plan @ HostedControlPlan::Native { .. }) = plan {
                output.add_engine_control(plan, false);
            }
            return output;
        }
        output = cx.wire(self, spec, output);
        if let Some(plan) = plan {
            output.add_engine_control(plan, false);
            if rail && let Some(binding) = read {
                output.require_bool(binding, missing);
            }
            if owner == InputOwner::Leaf {
                output.host_engine(Rc::clone(&self.map_event), self.skin);
            }
        }
        output
    }

    fn described(&mut self, mut output: Self::Output, about: About<'_>) -> Self::Output {
        let (hint, button) = (about.hint(), about.button());
        if hint.is_some() {
            self.state.tag_hint(output.widget_id());
        }
        if hint.is_some() || button.is_some() {
            output.describe(self.ctx, hint, button);
        }
        if let Some(role) = about.hover() {
            output.set_hover_fill(self.skin.rgba(role));
        }
        output
    }

    fn hit_region(
        &mut self,
        mut child: Self::Output,
        path: InternId,
        transform: Transform,
        region: Option<&HitRegion>,
        decorative: bool,
        _hosted: Option<&ExpandedNode>,
    ) -> Self::Output {
        let driven = self.ctx.ui.driven.then_some(path);
        child.constrain_input(region, decorative, transform, driven);
        child
    }

    fn hosted(&mut self, _: &ExpandedNode, mut child: Self::Output, _: Transform) -> Self::Output {
        child.host_engine(Rc::clone(&self.map_event), self.skin);
        child
    }

    fn illustrated(
        &mut self,
        path: InternId,
        frame: ArtFrame,
        spec: Option<&ControlSpec>,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Option<Self::Output> {
        let name = self.ctx.ui.resolve(path);
        let skin = self.skin.at(name);
        let mut painter = Illustrated::new(skin, spec, size);
        let declared = painter.length();
        let (grip, event) = Illustrated::input(&frame);
        let route = self.ctx.ui.route(path).to_owned();
        let policy = self.ctx.ui.press_policy(&route);
        let plan = policy
            .map(|policy| HostedControlPlan::illustrated(&route, policy, &frame, &mut painter));
        let mut leaf = Painted::pooled(painter, frame, skin, &self.ctx.ui.draw_buffers)
            .refreshing(refresh::illustrated(name.to_owned()));
        if plan.is_none() {
            leaf = leaf.interactive(grip, route, Rc::clone(&self.map_event), event);
        }
        let mut output = MasonryNode::control_leaf(leaf, declared);
        self.place(&mut output, path, transform, name);
        if let Some(plan) = plan {
            output.add_engine_control(plan, true);
            output.host_engine(Rc::clone(&self.map_event), skin);
        }
        output.watch_snapshot();
        Some(output)
    }

    fn invalid_geometry(&mut self, mut child: Self::Output, error: GeometryError) -> Self::Output {
        child.reject_geometry(error);
        child
    }

    fn layer(&mut self, mut child: Self::Output, path: &str) -> Self::Output {
        child.set_layer(self.ctx.presentation.and_then(|p| p.recording(path)));
        child
    }

    fn measured(&mut self, plan: Measured, branches: Vec<Self::Output>) -> Self::Output {
        let size = declared(plan.size);
        MasonryNode::document(NodeLayout::Measured(plan), size, branches, true, None, None)
    }

    fn modal(
        &mut self,
        modal: Modal<'_>,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        let content = content(self);
        let nothing = Size::new(Length::Fixed(0.0), Length::Fixed(0.0));
        let mut output =
            MasonryNode::document(NodeLayout::Stack, nothing, Vec::new(), false, None, None);
        let surface = (
            modal.path(),
            modal.is_open(),
            SurfaceKind::Modal,
            modal.flag(),
        );
        self.hang_surface(&mut output, surface, content, |content, declared, state| {
            NewWidget::new(ModalLayer::new(content, declared, state, self.skin)).erased()
        });
        output
    }

    fn module(&mut self, mut module: Module<'_>, content: Option<Self::Output>) -> Self::Output {
        let mut output = self
            .mount_module(&mut module, content)
            .rounded(module.round(), self.skin.chrome.frame.radius);
        if module.takes_drops() {
            let instance = self.ctx.ui.resolve(module.instance());
            let crossing = HostedControlPlan::crossing(instance);
            let zone = crossing.path().to_owned();
            output.takes_drops(
                zone,
                (
                    FrameSides::default(),
                    self.skin.rgba(self.skin.chrome.drop_zone_color),
                    self.skin.chrome.frame.border_width,
                ),
                Rc::clone(&self.state.pointer),
            );
            output.add_engine_control(crossing, true);
            output.host_engine(Rc::clone(&self.map_event), self.skin);
        }
        self.state.tag_placed(AreaKind::Module, output.widget_id());
        output
    }

    fn placed(&mut self, placement: PlacedMount<'_>, child: Self::Output) -> Self::Output {
        let declared = child.declared();
        let mut output =
            MasonryNode::document(NodeLayout::Stack, declared, vec![child], false, None, None);
        let grip = placement.write.map(|_| {
            let path = self.ctx.ui.route(placement.path).to_owned();
            output.add_engine_control(HostedControlPlan::Native { path: path.clone() }, true);
            Grip::new(path, placement.snap.clone(), Rc::clone(&self.map_event))
        });
        output.set_spot(Spot::new(placement.at, grip));
        if let Some(read) = placement.read {
            output.watch_spot(read);
        }
        output
    }

    fn popover(
        &mut self,
        popover: Popover<'_>,
        mut anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output {
        let content = content(self);
        anchor.host_engine(Rc::clone(&self.map_event), self.skin);
        let size = popover.size().map_or_else(|| anchor.declared(), declared);
        let mut output =
            MasonryNode::document(NodeLayout::Stack, size, vec![anchor], false, None, None);
        let surface = (
            popover.path(),
            popover.is_open(),
            SurfaceKind::popover(popover.choices.map(|rows| rows.count)),
            popover.flag(),
        );
        let (at, align, skin) = (popover.at(), popover.align(), self.skin);
        self.hang_surface(&mut output, surface, content, |content, declared, state| {
            NewWidget::new(PopoverLayer::new(content, declared, state, at, align, skin)).erased()
        });
        let path = self.ctx.ui.route(popover.path()).to_owned();
        output.set_primary(self.control_action(path, ControlAction::Activate));
        output
    }

    fn pressable(
        &mut self,
        path: InternId,
        presses: Presses,
        owner: InputOwner,
        child: Self::Output,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output {
        let declared = size.map_or_else(|| child.declared(), declared);
        let mut output =
            MasonryNode::document(NodeLayout::Stack, declared, vec![child], false, None, None);
        self.place(&mut output, path, transform, self.ctx.ui.resolve(path));
        output.add_engine_control(HostedControlPlan::pressable(self.ctx, path, presses), true);
        if owner == InputOwner::Leaf {
            output.host_engine(Rc::clone(&self.map_event), self.skin);
        }
        output
    }

    /// Preserve the child's height inside the scroll viewport.
    fn scroll(
        &mut self,
        id: InternId,
        child: Self::Output,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        let declared = size.map_or_else(|| child.declared(), declared);
        let path = self.ctx.ui.resolve(id);
        let view = self.state.window(path);
        let snap = self.ctx.scroll(path);
        view.borrow_mut().bind(path, snap);
        let bar = Bar::new(self.skin.at(path));
        let mut output = MasonryNode::document(
            NodeLayout::Scroll(Viewport::new(bar, Rc::clone(&view))),
            declared,
            vec![child],
            false,
            None,
            None,
        );
        output.hide_overflow(if snap.is_some() { 0.0 } else { bar.rail() });
        if snap.is_some() {
            output.align_scroll(path, self.state.clone(), view, Rc::clone(&self.map_event));
        }
        self.state.tag_path(path, output.widget_id());
        if snap.is_some() || bar.rack() {
            output.hold_keys();
        }
        output
    }

    fn slot(
        &mut self,
        children: Vec<GroupMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        let declared = size.map_or(Size::new(Length::Fill, Length::Shrink), declared);
        let (layouts, nodes) = self.flow(children);
        MasonryNode::document(
            NodeLayout::Flex(
                Flex::new(
                    Axis::Vertical,
                    Length::Fill,
                    declared.height,
                    Padding::default(),
                    self.skin.layout.grid_gap,
                    Alignment::Start,
                    layouts,
                )
                .align_main(Alignment::Center),
            ),
            declared,
            nodes,
            true,
            None,
            None,
        )
    }

    fn split(
        &mut self,
        axis: Axis,
        measure: Option<MeasureAxis>,
        children: Vec<SplitMount<Self::Output>>,
    ) -> Self::Output {
        let mut layouts: Vec<ChildLayout> = Vec::with_capacity(children.len());
        let mut nodes: Vec<MasonryNode<Action>> = Vec::with_capacity(children.len());
        for mut cell in children {
            let block = self.block(cell.block, &mut cell.output);
            layouts.push(
                ChildLayout::cell(axis, cell.size, cell.weight)
                    .within(cell.band)
                    .blocked(block),
            );
            nodes.push(cell.output);
        }
        let split = MasonryNode::document(
            NodeLayout::Flex(Flex::split(axis, layouts).measure(measure)),
            Size::new(Length::Fill, Length::Fill),
            nodes,
            true,
            None,
            None,
        );
        self.state.tag_placed(AreaKind::Split, split.widget_id());
        split
    }

    fn stage(
        &mut self,
        children: Vec<StageMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output {
        let children = children
            .into_iter()
            .map(|mut child| {
                let block = self.block(child.block, &mut child.output);
                (block, child.floats, child.output)
            })
            .collect();
        MasonryNode::stage(size, children)
    }

    delegate::delegate! {
        to self {
            #[call(mount_group)]
            fn group(&mut self, group: Group<'_>, children: Vec<GroupMount<Self::Output>>) -> Self::Output;
            #[call(fit_window)]
            fn window(&mut self, content: Self::Output, resize_edges: bool) -> Self::Output;
        }
    }
}

fn text_padding_x(style: TextStyle, skin: &Skin) -> f32 {
    match style {
        TextStyle::VisFooter => skin.vis.footer_padding_x,
        TextStyle::VisMeta => skin.vis.index_padding_x,
        TextStyle::VisTitle => skin.vis.name_padding_x,
        _ => 0.0,
    }
}
