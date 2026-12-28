use std::{
    cell::{Cell, RefCell},
    marker::PhantomData,
    rc::Rc,
};

use kithara_platform::sync::Arc;
use kithara_test_macros as kithara;
use masonry::{
    app::RenderRoot,
    core::{NewWidget, Widget, WidgetId, WidgetPod},
    kurbo::{Point, Rect as MasonryRect},
};

use super::{mount::NodeLayout, spot::Spot};
use crate::{
    backends::affine,
    draw::{Pt, Rgba, Transform},
    expand::{Binding, ButtonSpec, ColorSpec, HintSpec},
    hosts::{
        hosted::HostedControlPlan::{self, Activation, Crossing, Knob, Native},
        solve,
    },
    ids::InternId,
    layout::{FrameCorners, FrameSides},
    masonry::{
        hosted::MasonryHostedState,
        retained::{
            custom::HostAction,
            menu::PickerLayer,
            node::{ButtonAccess, Detent, Face, Faces, Node},
            picker::{EngineTarget, HostedEngine},
            popover::{PopoverState, SurfaceKind},
        },
    },
    render::{Published, Skin, document::Ctx, theme::RenderPalette},
    size::SizeSpec,
    skin::ColorRole,
};

/// Whether the document hides one block right now.
///
/// The enclosing flow reads this flag at layout, and the root updates
/// it from the document. The block stays mounted either way, avoiding
/// rebuilds when visibility toggles.
#[derive(Default)]
pub(crate) struct BlockState {
    hidden: Cell<bool>,
}

impl BlockState {
    /// Records what the document says now, answering whether that is news.
    pub(crate) fn latch(&self, hidden: bool) -> bool {
        let changed = self.hidden.get() != hidden;
        self.hidden.set(hidden);
        changed
    }

    delegate::delegate! {
        to self.hidden {
            #[call(get)]
            pub(crate) fn is_hidden(&self) -> bool;
        }
    }
}

/// A node's box: fixed at mount, or its stage's box at layout.
#[derive(Clone, derive_more::From)]
pub(crate) enum Natural {
    #[from]
    Fixed(solve::Size<solve::Length>),
    Stage(Rc<StageSize>),
}

impl Natural {
    pub(crate) fn now(&self) -> solve::Size<solve::Length> {
        match self {
            Self::Fixed(size) => *size,
            Self::Stage(stage) => stage.now(),
        }
    }
}

/// One child of a stage: the block hiding it, whether it floats above the
/// stage, and its box.
type StageChild<T = Natural> = (Option<Rc<BlockState>>, bool, T);

pub(crate) struct StageSize {
    size: Option<SizeSpec>,
    children: Vec<StageChild>,
}

impl StageSize {
    pub(crate) const fn new(size: Option<SizeSpec>, children: Vec<StageChild>) -> Self {
        Self { size, children }
    }

    pub(crate) fn in_flow(&self) -> impl Iterator<Item = bool> + '_ {
        self.children
            .iter()
            .zip(self.shown())
            .map(|((_, floats, _), shown)| shown && !floats)
    }

    pub(crate) fn now(&self) -> solve::Size<solve::Length> {
        let first = self
            .children
            .iter()
            .zip(self.in_flow())
            .find_map(|((_, _, natural), on)| on.then(|| natural.now()));
        self.size
            .map(solve::declared)
            .or(first)
            .unwrap_or(solve::declared(SizeSpec::FILL))
    }

    pub(crate) fn shown(&self) -> impl Iterator<Item = bool> + '_ {
        self.children
            .iter()
            .map(|(block, _, _)| !block.as_ref().is_some_and(|block| block.is_hidden()))
    }
}

/// The blocks a mounted thing stands inside; any hidden one leaves it unread.
#[derive(Default)]
pub(crate) struct Enclosing(Vec<Rc<BlockState>>);

impl Enclosing {
    pub(crate) fn shown(&self) -> bool {
        self.0.iter().all(|block| !block.is_hidden())
    }
}

pub(crate) struct Within<T> {
    pub(crate) item: T,
    pub(crate) within: Enclosing,
}

impl<T> From<T> for Within<T> {
    fn from(item: T) -> Self {
        Self {
            item,
            within: Enclosing::default(),
        }
    }
}

/// What the root reads again on every refresh, registered as the tree is built.
#[derive(Default)]
pub(crate) struct Registrations {
    pub(crate) watched: Vec<Within<Watched>>,
    pub(crate) blocks: Vec<Within<BlockRegistration>>,
    pub(crate) popovers: Vec<Within<PopoverRegistration>>,
    pub(crate) engines: Vec<Within<Rc<HostedEngine>>>,
    pub(crate) engine_targets: Vec<Within<EngineTarget>>,
    /// Every rack. A rack inside another one stands before it.
    pub(crate) racks: Vec<Rc<NodeBox>>,
}

impl Registrations {
    pub(crate) fn extend(&mut self, other: Self) {
        self.watched.extend(other.watched);
        self.blocks.extend(other.blocks);
        self.popovers.extend(other.popovers);
        self.engines.extend(other.engines);
        self.engine_targets.extend(other.engine_targets);
        self.racks.extend(other.racks);
    }

    fn hides(&mut self, flow: WidgetId, blocks: Vec<(Binding, Rc<BlockState>)>) {
        self.blocks
            .extend(blocks.into_iter().map(|(hidden, state)| {
                BlockRegistration {
                    hidden,
                    state,
                    flow,
                    requires_bool: false,
                }
                .into()
            }));
    }

    fn stands_in(&mut self, block: &Rc<BlockState>) {
        let within = self
            .watched
            .iter_mut()
            .map(|watched| &mut watched.within)
            .chain(self.blocks.iter_mut().map(|inner| &mut inner.within))
            .chain(self.popovers.iter_mut().map(|popover| &mut popover.within))
            .chain(self.engines.iter_mut().map(|engine| &mut engine.within))
            .chain(
                self.engine_targets
                    .iter_mut()
                    .map(|target| &mut target.within),
            );
        for enclosing in within {
            enclosing.0.push(Rc::clone(block));
        }
    }

    fn watch(&mut self, watched: Watched) {
        self.watched.push(watched.into());
    }
}

pub(crate) struct BlockRegistration {
    pub(crate) requires_bool: bool,
    pub(crate) hidden: Binding,
    pub(crate) state: Rc<BlockState>,
    /// The flow that hides it, which is the node whose layout has to run again
    /// once the answer changes.
    pub(crate) flow: WidgetId,
}

/// One popover the tree mounted, and what a root needs to keep it in step with
/// the document it came from.
///
/// A retained tree mounts surfaces open or shut to keep its shape.
/// The flag sits beside it because opening controls visibility of the
/// whole surface, not an internal value.
pub(crate) struct PopoverRegistration {
    pub(crate) flag: Binding,
    pub(crate) dismiss: Rc<dyn Fn() -> HostAction>,
    pub(crate) state: Rc<PopoverState>,
    /// Only engines in the surface content receive hits inside its bounds.
    pub(crate) controls: Vec<WidgetId>,
    pub(crate) anchor: WidgetId,
    pub(crate) layer: WidgetId,
}

impl PopoverRegistration {
    pub(crate) fn owns_press(&self, root: &RenderRoot, point: Point, anchor: MasonryRect) -> bool {
        self.state.surface().contains(point)
            && (!anchor.contains(point)
                || root
                    .get_widget(self.layer)
                    .and_then(|layer| layer.find_widget_under_pointer(point))
                    .is_some_and(|hit| hit.id() != self.layer))
    }

    /// Whether `node` stands in this surface.
    pub(crate) fn holds(&self, root: &RenderRoot, node: WidgetId) -> bool {
        root.get_widget(self.layer)
            .is_some_and(|layer| layer.find_widget_by_id(node).is_some())
    }
}

pub(crate) struct WindowTracker {
    pub(crate) layer: Option<WidgetId>,
    pub(crate) pointer: Rc<Cell<Option<Pt>>>,
    /// Whether the last reading found anything, which is when the layer has to
    /// be painted again as the pointer moves.
    pub(crate) carrying: bool,
    pub(crate) drops: bool,
}

pub(crate) enum ColorTarget {
    ActiveBackground { alpha: f32 },
    Text { active_uses_base: bool },
}

pub(crate) struct BoundColor {
    source: ColorSpec,
    flag: Option<Binding>,
    palette: Arc<RenderPalette>,
    target: ColorTarget,
}

impl BoundColor {
    pub(crate) fn apply(&self, ctx: Ctx<'_, '_>, node: &mut Node) -> bool {
        let Some(role) = ctx.color_role(Some(&self.source)) else {
            return false;
        };
        let color = self.palette[role];
        let on = ctx.flag(self.flag.as_ref());
        match self.target {
            ColorTarget::ActiveBackground { alpha } => {
                node.tint_background(Rgba { a: alpha, ..color }, on)
            }
            ColorTarget::Text { active_uses_base } => {
                node.tint_text(role, color, on, active_uses_base)
            }
        }
    }
}

/// One mounted leaf and the document source it re-reads without rebuilding.
pub(crate) enum Watched {
    Read {
        id: WidgetId,
        binding: Binding,
    },
    Snapshot {
        id: WidgetId,
    },
    About {
        id: WidgetId,
        hint: Option<HintSpec>,
        pressed: Option<Binding>,
    },
    /// A leaf some object places. Its pose comes from the document walk rather
    /// than from an endpoint of its own, so it is re-read by path.
    Placed {
        id: WidgetId,
        path: InternId,
    },
    /// Placement changes require layout.
    Spot {
        id: WidgetId,
        binding: Binding,
    },
    /// Update the face when the flag changes.
    Lit {
        id: WidgetId,
        flag: Binding,
    },
    Color {
        id: WidgetId,
        appearance: Box<BoundColor>,
    },
    /// Content the application installed at a path, repainted when the
    /// application says the state it shows changed.
    Custom {
        id: WidgetId,
        path: String,
    },
    Zone {
        id: WidgetId,
        path: String,
    },
}

impl Watched {
    pub(crate) fn show(&self, root: &mut RenderRoot, ctx: Ctx<'_, '_>) -> bool {
        match self {
            Self::Read { id, binding } => ctx.read(binding).is_some_and(|value| {
                show_node(root, *id, |node| {
                    let before = node.text_size();
                    let shown = node.show_live(&value);
                    (shown, shown && node.text_size() != before)
                })
            }),
            Self::Snapshot { id } => show_node(root, *id, |node| {
                let before = node.text_size();
                let shown = node.refresh(ctx);
                (shown, shown && node.text_size() != before)
            }),
            Self::Spot { id, binding } => ctx
                .point(Some(binding))
                .is_some_and(|at| show_node(root, *id, |node| (node.move_spot(at), true))),
            Self::Lit { id, flag } => {
                let on = ctx.flag(Some(flag));
                show_node(root, *id, |node| (node.light(on), false))
            }
            Self::Color { id, appearance } => {
                show_node(root, *id, |node| (appearance.apply(ctx, node), false))
            }
            Self::About { id, hint, pressed } => show_node(root, *id, |node| {
                let hinted = hint
                    .as_ref()
                    .is_some_and(|hint| node.set_hint(ctx.hint(Some(hint)).map(str::to_owned)));
                let turned = pressed
                    .as_ref()
                    .is_some_and(|flag| node.set_pressed(ctx.flag(Some(flag))));
                (hinted || turned, false)
            }),
            Self::Custom { .. } | Self::Placed { .. } | Self::Zone { .. } => false,
        }
    }
}

/// Applies `show` to `id`; returns whether the node changed. Moves trigger layout.
fn show_node(
    root: &mut RenderRoot,
    id: WidgetId,
    show: impl FnOnce(&mut Node) -> (bool, bool),
) -> bool {
    root.edit_widget(id, |mut widget| {
        let mut node = widget.downcast::<Node>();
        let state = |node: &Node| {
            node.artwork()
                .map(|frame| (frame.control.clone(), frame.active, frame.disabled))
        };
        let before = state(node.widget);
        let (shown, relayout) = show(node.widget);
        if shown && before != state(node.widget) {
            node.ctx.request_accessibility_update();
        }
        if shown && relayout {
            node.ctx.request_layout();
        } else if shown {
            node.ctx.request_render();
        }
        if shown {
            node.ctx.request_accessibility_update();
        }
        shown
    })
}

/// The root updates this shared box after scrolling because Masonry sends no widget callback.
pub(crate) struct NodeBox {
    pub(crate) area: Rc<Cell<MasonryRect>>,
    pub(crate) node: WidgetId,
    /// Whether the node stands in a surface, above every viewport of the page.
    floats: Cell<bool>,
    /// The viewports the node stands in, each with the width of its rails. A
    /// viewport hides what is outside its box and under its rails.
    viewports: RefCell<Vec<ViewportClip>>,
}

impl NodeBox {
    fn new(node: WidgetId) -> Self {
        Self {
            node,
            area: Rc::default(),
            floats: Cell::default(),
            viewports: RefCell::default(),
        }
    }

    /// The part of the box that the viewports around it leave visible.
    pub(crate) fn shown(&self) -> MasonryRect {
        self.viewports
            .borrow()
            .iter()
            .fold(self.area.get(), |shown, (viewport, rail)| {
                shown.intersect(viewport.get().inset((-rail, 0.0)))
            })
    }

    /// Whether the node is visible at this point.
    pub(crate) fn shows(&self, at: Pt) -> bool {
        self.shown().contains(Point::new(at.x.into(), at.y.into()))
    }
}

type ViewportClip = (Rc<Cell<MasonryRect>>, f64);
pub(crate) type LayerParts = (
    NewWidget<Node>,
    solve::Size<solve::Length>,
    Vec<NewWidget<dyn Widget>>,
    Registrations,
    Vec<Rc<NodeBox>>,
    Vec<WidgetId>,
    Option<WindowTracker>,
);
pub(crate) type RootParts = (
    NewWidget<dyn Widget>,
    Vec<NewWidget<dyn Widget>>,
    Registrations,
    Vec<Rc<NodeBox>>,
    Vec<WidgetId>,
    Option<WindowTracker>,
);

/// A retained Masonry tree produced by the document facade.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct MasonryNode<Action> {
    widget: NewWidget<Node>,
    #[field(get(deref = false), vis = "pub(crate)")]
    natural: Natural,
    action: PhantomData<fn() -> Action>,
    layers: Vec<NewWidget<dyn Widget>>,
    registrations: Registrations,
    block: Option<(Binding, Rc<BlockState>)>,
    /// Interactive surfaces on the same node share this box.
    geometry: Option<Rc<NodeBox>>,
    boxes: Vec<Rc<NodeBox>>,
    native: Vec<WidgetId>,
    window: Option<WindowTracker>,
}

impl<Action> MasonryNode<Action> {
    pub(crate) fn add_active_background(&mut self, shown: bool) {
        let gate = Rc::new(BlockState::default());
        gate.latch(!shown);
        self.widget.widget.background_gate = Some(Rc::clone(&gate));
        let within = self.add_engine_control(HostedControlPlan::native(""), true);
        within.0.push(gate);
    }

    pub(crate) fn add_engine_control(
        &mut self,
        plan: HostedControlPlan<MasonryHostedState>,
        prepend: bool,
    ) -> &mut Enclosing {
        self.widget.widget.pointer_target |= !matches!(plan, Native { .. } | Crossing { .. });
        let target = EngineTarget::new(self.node_box(), plan);
        let targets = &mut self.registrations.engine_targets;
        if let Activation { path, .. } = &target.plan {
            for child in targets.iter_mut() {
                if matches!(child.item.plan, Native { .. } | Knob(_)) {
                    child.item.parent.get_or_insert_with(|| path.clone());
                }
            }
        }
        let index = if prepend { 0 } else { targets.len() };
        targets.insert(index, target.into());
        &mut targets[index].within
    }

    pub(crate) fn add_popover(
        &mut self,
        layer: WidgetId,
        flag: &Binding,
        state: Rc<PopoverState>,
        dismiss: Rc<dyn Fn() -> HostAction>,
        controls: Vec<WidgetId>,
    ) {
        self.registrations.popovers.push(
            PopoverRegistration {
                layer,
                state,
                dismiss,
                controls,
                anchor: self.widget.id(),
                flag: flag.clone(),
            }
            .into(),
        );
    }

    fn assemble(
        layout: NodeLayout,
        natural: Natural,
        children: Vec<Self>,
        background: Option<Rgba>,
        frame: Option<(FrameSides, Rgba, f32)>,
    ) -> Self {
        let mut child_widgets: Vec<WidgetPod<Node>> = Vec::with_capacity(children.len());
        let mut layers: Vec<NewWidget<dyn Widget>> = Vec::new();
        let mut registrations = Registrations::default();
        let mut boxes: Vec<Rc<NodeBox>> = Vec::new();
        let mut native: Vec<WidgetId> = Vec::new();
        let mut window = None;
        let mut blocks: Vec<(Binding, Rc<BlockState>)> = Vec::new();
        for child in children {
            layers.extend(child.layers);
            registrations.extend(child.registrations);
            blocks.extend(child.block);
            boxes.extend(child.boxes);
            native.extend(child.native);
            window = merge_window(window, child.window);
            child_widgets.push(child.widget.to_pod());
        }
        let widget = NewWidget::new(Node::new(
            layout,
            natural.now(),
            child_widgets,
            background,
            frame,
        ));
        if widget.widget.is_native() {
            native.push(widget.id());
        }
        registrations.hides(widget.id(), blocks);
        Self {
            widget,
            natural,
            layers,
            registrations,
            boxes,
            native,
            window,
            action: PhantomData,
            block: None,
            geometry: None,
        }
    }

    /// The module shell's own bars, and whatever they hold.
    ///
    /// Chrome holds shell furniture and names no document path. Neither
    /// chrome nor its descendants are announced as document nodes.
    pub(crate) fn chrome(
        layout: NodeLayout,
        declared: solve::Size<solve::Length>,
        children: Vec<Self>,
        background: Option<Rgba>,
        frame: Option<(FrameSides, Rgba, f32)>,
    ) -> Self {
        Self::assemble(layout, declared.into(), children, background, frame)
    }

    pub(crate) fn declared(&self) -> solve::Size<solve::Length> {
        self.natural.now()
    }

    pub(crate) fn describe(
        &mut self,
        ctx: Ctx<'_, '_>,
        hint: Option<&HintSpec>,
        button: Option<&ButtonSpec>,
    ) {
        let node = &mut self.widget.widget;
        node.pointer_target |= hint.is_some();
        node.set_hint(ctx.hint(hint).map(str::to_owned));
        let pressed = button.and_then(|button| button.active.as_ref());
        if let Some(button) = button {
            node.button = Some(ButtonAccess {
                name: ctx.ui.resolve(button.name).to_owned(),
                pressed: pressed.map(|flag| ctx.flag(Some(flag))),
            });
        }
        let hint = hint.filter(|hint| matches!(hint, HintSpec::Read(_)));
        if hint.is_some() || pressed.is_some() {
            self.registrations.watch(Watched::About {
                hint: hint.cloned(),
                id: self.widget.id(),
                pressed: pressed.cloned(),
            });
        }
    }

    /// A node standing for one node of the document.
    ///
    /// Announced at build time with whether its children are document
    /// nodes. Wrappers that only place, press, or scroll a child speak for
    /// their whole subtree.
    pub(crate) fn document(
        layout: NodeLayout,
        natural: impl Into<Natural>,
        children: Vec<Self>,
        exposes_children: bool,
        background: Option<Rgba>,
        frame: Option<(FrameSides, Rgba, f32)>,
    ) -> Self {
        let node = Self::assemble(layout, natural.into(), children, background, frame);
        kithara::probe_event!(
            masonry_document_node,
            exposes_children,
            widget = node.widget.id().to_raw()
        );
        node
    }

    pub(crate) fn drops(&self) -> bool {
        self.window.as_ref().is_some_and(|window| window.drops)
    }

    pub(crate) fn furniture(
        layout: NodeLayout,
        declared: solve::Size<solve::Length>,
        background: Option<Rgba>,
    ) -> Self {
        Self::chrome(layout, declared, Vec::new(), background, None)
    }

    pub(crate) fn hidden_by(&mut self, hidden: Binding, state: &Rc<BlockState>) {
        self.registrations.stands_in(state);
        self.block = Some((hidden, Rc::clone(state)));
    }

    pub(crate) fn host_engine(
        &mut self,
        map_event: Rc<dyn Fn(Published) -> HostAction>,
        skin: &Skin,
    ) {
        if self.registrations.engine_targets.is_empty() {
            return;
        }
        let targets = std::mem::take(&mut self.registrations.engine_targets);
        let raises_menu = targets
            .iter()
            .any(|target| matches!(target.item.plan, HostedControlPlan::Picker { .. }));
        let engine = HostedEngine::new(
            self.widget.id(),
            targets,
            map_event,
            skin.rgba(ColorRole::AccentStrong),
        );
        if raises_menu {
            let layer = NewWidget::new(PickerLayer::new(Rc::clone(&engine), skin));
            engine.set_menu_layer(layer.id());
            self.layers.push(layer.erased());
        }
        self.registrations
            .engines
            .insert(0, Rc::clone(&engine).into());
        self.widget.widget.set_engine(engine);
    }

    pub(crate) fn lights(&mut self, flag: Binding, faces: Option<Faces>) {
        if let Some(faces) = faces {
            self.widget.widget.set_faces(faces);
        }
        let id = self.widget.id();
        self.registrations.watch(Watched::Lit { flag, id });
    }

    /// Places the mounted leaf in every enclosing object's pose. The pose
    /// sets the Masonry transform, moving paint and hit-test regions
    /// together. Presses invert that transform into leaf space.
    /// Non-invertible poses are reported; they still paint but reject
    /// pointers.
    pub(crate) fn place(&mut self, path: &str, transform: Transform) {
        if !transform.is_invertible() {
            tracing::warn!(%path, "`{path}` will not take the pointer: its pose has no inverse");
        }
        self.widget.options.transform = affine(transform);
        self.widget.widget.place(transform);
    }

    /// Round the corners that touch the window.
    pub(crate) fn rounded(mut self, round: FrameCorners, radius: f32) -> Self {
        self.widget.widget.set_round(round, radius);
        self
    }

    pub(crate) fn set_window_layer(
        &mut self,
        pointer: Rc<Cell<Option<Pt>>>,
        layer: WidgetId,
        drops: bool,
    ) {
        self.window = Some(WindowTracker {
            pointer,
            carrying: false,
            drops,
            layer: Some(layer),
        });
    }

    pub(crate) fn set_window_pointer(&mut self, pointer: Rc<Cell<Option<Pt>>>) {
        match &mut self.window {
            Some(window) => window.pointer = pointer,
            None => {
                self.window = Some(WindowTracker {
                    pointer,
                    layer: None,
                    carrying: false,
                    drops: false,
                });
            }
        }
    }

    pub(crate) fn set_window_tracker(&mut self, tracker: WindowTracker) {
        self.window = Some(tracker);
    }

    pub(crate) fn stage(size: Option<SizeSpec>, children: Vec<StageChild<Self>>) -> Self {
        let (sized, nodes) = children
            .into_iter()
            .map(|(block, floats, node)| ((block, floats, node.natural.clone()), node))
            .unzip();
        let size = Rc::new(StageSize::new(size, sized));
        Self::document(
            NodeLayout::Stage(Rc::clone(&size)),
            Natural::Stage(size),
            nodes,
            true,
            None,
            None,
        )
    }

    pub(crate) fn takes_drops(
        &mut self,
        path: String,
        frame: (FrameSides, Rgba, f32),
        pointer: Rc<Cell<Option<Pt>>>,
    ) {
        let node = &mut self.widget.widget;
        let idle = node.face();
        node.set_faces(Faces {
            idle,
            lit: Face {
                frame: Some(frame),
                ..idle
            },
        });
        let id = self.widget.id();
        self.registrations.watch(Watched::Zone { path, id });
        self.window = merge_window(
            self.window.take(),
            Some(WindowTracker {
                pointer,
                layer: None,
                carrying: false,
                drops: true,
            }),
        );
    }

    pub(crate) fn watch(&mut self, binding: &Binding) {
        let id = self.widget.id();
        let binding = binding.clone();
        self.registrations.watch(Watched::Read { id, binding });
    }

    pub(crate) fn watch_color(
        &mut self,
        source: &ColorSpec,
        flag: Option<&Binding>,
        skin: &Skin,
        target: ColorTarget,
    ) {
        self.registrations.watch(Watched::Color {
            id: self.widget.id(),
            appearance: Box::new(BoundColor {
                source: source.clone(),
                flag: flag.cloned(),
                palette: Arc::clone(&skin.palette),
                target,
            }),
        });
    }

    pub(crate) fn watch_custom(&mut self, path: &str) {
        let id = self.widget.id();
        let path = path.to_owned();
        self.registrations.watch(Watched::Custom { id, path });
    }

    pub(crate) fn watch_placement(&mut self, path: InternId) {
        let id = self.widget.id();
        self.registrations.watch(Watched::Placed { path, id });
    }

    pub(crate) fn watch_snapshot(&mut self) {
        let id = self.widget.id();
        self.registrations.watch(Watched::Snapshot { id });
    }

    pub(crate) fn watch_spot(&mut self, binding: &Binding) {
        let id = self.widget.id();
        let binding = binding.clone();
        self.registrations.watch(Watched::Spot { id, binding });
    }

    pub(crate) fn widget_id(&self) -> WidgetId {
        self.widget.id()
    }

    delegate::delegate! {
        to self.widget.widget {
            pub(crate) fn set_primary(&mut self, primary: Box<dyn Fn() -> HostAction>);
            pub(crate) fn set_detent(&mut self, detent: Detent);
            pub(crate) fn set_faces(&mut self, faces: Faces);
            pub(crate) fn set_spot(&mut self, spot: Spot);
        }
        to self.layers {
            #[call(push)]
            pub(crate) fn add_layer(&mut self, layer: NewWidget<dyn Widget>);
            #[call(extend)]
            pub(crate) fn append_layers(&mut self, layers: Vec<NewWidget<dyn Widget>>);
        }
        to self.registrations {
            #[call(extend)]
            pub(crate) fn append_registrations(&mut self, registrations: Registrations);
        }
        to self.native {
            #[call(extend)]
            pub(crate) fn append_native(&mut self, native: Vec<WidgetId>);
        }
    }
}

/// Where the node stands, and what hides it there.
impl<Action> MasonryNode<Action> {
    /// Takes over the boxes of a surface that hangs on this node.
    pub(crate) fn append_floating(&mut self, boxes: Vec<Rc<NodeBox>>) {
        for stood in &boxes {
            stood.floats.set(true);
        }
        self.boxes.extend(boxes);
    }

    /// The cell the root fills with the box this node stands in.
    pub(crate) fn geometry(&mut self) -> Rc<Cell<MasonryRect>> {
        Rc::clone(&self.node_box().area)
    }

    fn node_box(&mut self) -> Rc<NodeBox> {
        if let Some(stood) = &self.geometry {
            return Rc::clone(stood);
        }
        let stood = Rc::new(NodeBox::new(self.widget.id()));
        self.geometry = Some(Rc::clone(&stood));
        self.boxes.push(Rc::clone(&stood));
        stood
    }

    /// Makes this node a viewport with rails this wide: what stands in it is
    /// hidden outside its box and under the rails. A surface that hangs on a
    /// node inside stands above it.
    pub(crate) fn hide_overflow(&mut self, rail: f32) {
        let viewport = self.geometry();
        for stood in &self.boxes {
            if !Rc::ptr_eq(&stood.area, &viewport) && !stood.floats.get() {
                stood
                    .viewports
                    .borrow_mut()
                    .push((Rc::clone(&viewport), rail.into()));
            }
        }
    }

    /// Makes this node a rack, which holds the keys after a press in it.
    pub(crate) fn hold_keys(&mut self) {
        let rack = self.node_box();
        self.registrations.racks.push(rack);
    }

    pub(crate) fn require_bool(&mut self, binding: &Binding, missing: bool) {
        let state = Rc::new(BlockState::default());
        state.latch(missing);
        self.registrations.stands_in(&state);
        self.widget.widget.availability = Some(Rc::clone(&state));
        self.registrations.blocks.push(
            BlockRegistration {
                hidden: binding.clone(),
                state,
                flow: self.widget.id(),
                requires_bool: true,
            }
            .into(),
        );
    }
}

impl<Action> From<MasonryNode<Action>> for LayerParts {
    fn from(node: MasonryNode<Action>) -> Self {
        (
            node.widget,
            node.natural.now(),
            node.layers,
            node.registrations,
            node.boxes,
            node.native,
            node.window,
        )
    }
}

impl<Action> From<MasonryNode<Action>> for RootParts {
    fn from(node: MasonryNode<Action>) -> Self {
        (
            node.widget.erased(),
            node.layers,
            node.registrations,
            node.boxes,
            node.native,
            node.window,
        )
    }
}

fn merge_window(
    left: Option<WindowTracker>,
    right: Option<WindowTracker>,
) -> Option<WindowTracker> {
    match (left, right) {
        (Some(window), Some(child)) => Some(WindowTracker {
            pointer: window.pointer,
            layer: window.layer.or(child.layer),
            carrying: window.carrying || child.carrying,
            drops: window.drops || child.drops,
        }),
        (Some(window), None) | (None, Some(window)) => Some(window),
        (None, None) => None,
    }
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

/// The widgets the application installed its own content in at `path`; the
/// branches of an adaptive block can mount one path more than once.
pub(crate) fn installed_at(watched: &[Within<Watched>], path: &str) -> Vec<WidgetId> {
    watched
        .iter()
        .filter_map(|watched| match &watched.item {
            Watched::Custom { id, path: at } if at == path => Some(*id),
            _ => None,
        })
        .collect()
}
