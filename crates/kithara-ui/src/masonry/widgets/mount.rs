use std::{cell::RefCell, rc::Rc};

use masonry::{
    core::{BoxConstraints, LayoutCtx, WidgetPod},
    kurbo::{Affine, Point, Rect, Size as MasonrySize},
};
use num_traits::cast::AsPrimitive;

use super::built::StageSize;
use crate::{
    atoms::painter::ControlPainter,
    backends::affine,
    draw::{DrawListBuilder, Pt, Rect as DrawRect},
    expand::{Binding, BindingKind, ControlSpec, MeasureSpec},
    hosts::{
        controls::{Draws, Reading},
        hosted::HostedControlPlan,
        scroll::{Bar, Window},
        solve::{Alignment, Length, Limits, Size},
        window::{controls::ControlsProgram, title::TitleProgram},
    },
    interact::{CursorShape, Hit, Input, Outcome},
    layout::{FittedViewport, Viewport as DesignViewport},
    masonry::{
        custom::Respoken,
        hosted::MasonryHostedState,
        refresh::{DataRefresh, Refresh},
        retained::{
            MasonryHost, MasonryNode, Painted,
            controls::{Retained, SearchLeaf, TableLeaf, TreeLeaf},
            flex::{Flex, box_constraints, normalized},
            leaf::{DragProgram, Leaf},
            node::Node,
        },
    },
    module::{TabSide, TextAlign},
    mount,
    mount::{
        label::text::host::Text,
        panel::{context_bar::host::ContextBar, custom::host::Custom, shader::host::Shader},
        scalar::fader::host::Fader,
        window::title_bar::host::TitleBar,
    },
    render::{InputOwner, ReadValue, Skin, document::Measured},
    size::Snapshot,
};

/// How one built-in control becomes a leaf of the retained tree.
///
/// Defaults to an empty box of the right size. This host paints a
/// control only once its painter is neutral, keeping its space until
/// then. The census in `tests` tracks waiting controls.
pub(crate) trait NodeControl {
    fn leaf<A>(&self, _host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        MasonryNode::empty(cx.declared)
    }

    /// Extra attachments after leaf creation. Examples include a window
    /// layer for move controls and a settings action for the settings
    /// button.
    fn wire<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>, output: &mut MasonryNode<A>)
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let _ = (host, cx, output);
    }
}

pub(crate) struct Cx<'a> {
    pub(crate) value: Option<ReadValue<'a>>,
    /// The skin this instance wears, which is the host's own unless the skin
    /// names this path.
    pub(crate) skin: &'a Skin,
    pub(crate) path: &'a str,
    pub(crate) reading_path: &'a str,
    pub(crate) owner: InputOwner,
    pub(crate) plan: Option<&'a HostedControlPlan<MasonryHostedState>>,
    pub(crate) read: Option<&'a Binding>,
    pub(crate) declared: Size<Length>,
}

impl NodeControl for Fader {
    fn leaf<A: std::fmt::Debug + Send + 'static>(
        &self,
        host: &MasonryHost<'_, A>,
        cx: &Cx<'_>,
    ) -> MasonryNode<A> {
        drawn(&self.bound(host.ctx.ui, cx.path), host, cx, |_| {
            let read = cx.read?.clone();
            Some(Box::new(move |data, ctx| {
                let value = mount::scalar::fader::host::sample(ctx.read(&read).as_ref());
                std::mem::replace(&mut data.value, value) != value
            }))
        })
    }
}

impl NodeControl for mount::Drag {
    fn wire<A>(&self, host: &MasonryHost<'_, A>, _cx: &Cx<'_>, output: &mut MasonryNode<A>)
    where
        A: std::fmt::Debug + Send + 'static,
    {
        host.add_window_layer(output, DragProgram);
    }
}

impl NodeControl for TitleBar {
    fn wire<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>, output: &mut MasonryNode<A>)
    where
        A: std::fmt::Debug + Send + 'static,
    {
        host.add_window_layer(
            output,
            TitleProgram::new(host.ctx.ui.resolve(self.label), cx.skin),
        );
    }
}

impl NodeControl for mount::Controls {
    fn wire<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>, output: &mut MasonryNode<A>)
    where
        A: std::fmt::Debug + Send + 'static,
    {
        host.add_window_layer(output, ControlsProgram::new(self.style, cx.skin));
    }
}

impl NodeControl for mount::Vis {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let value = cx.read.and_then(|binding| host.ctx.read(binding));
        let preset = cx
            .read
            .filter(|binding| binding.kind != BindingKind::Command)
            .map(|binding| host.ctx.ui.resolve(binding.key).to_owned());
        host.vis_leaf(preset, value, cx.declared)
    }
}

impl NodeControl for Shader<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let mut output = host.shader_leaf(self.spec.clone(), cx.path.to_owned(), cx.declared);
        output.watch_snapshot();
        output
    }
}

impl NodeControl for Custom {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let kind = host.ctx.ui.resolve(self.kind);
        let Some(mut widget) = host.ctx.kinds.and_then(|kinds| kinds.make(kind)) else {
            tracing::error!(kind, path = cx.path, "no registered widget for this kind");
            return MasonryNode::empty(cx.declared);
        };
        if let Some(axes) = host.previous_axes(cx.reading_path) {
            widget.restore_axes(axes);
        }
        let map = Rc::clone(&host.map_event);
        host.custom_leaf(
            Box::new(Respoken::new(widget, move |event| map(event))),
            Some(kind),
            cx.declared,
        )
    }
}

macro_rules! hosted_controls {
    ($($control:ty => $variant:ident, $leaf:ident, $message:literal);+ $(;)?) => {
        $(
            impl NodeControl for $control {
                fn leaf<A>(&self, _host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
                where
                    A: std::fmt::Debug + Send + 'static,
                {
                    let Some(HostedControlPlan::$variant(plan)) = cx.plan else {
                        tracing::error!(
                            control_path = cx.path,
                            engine_entry = "hosted plan",
                            $message
                        );
                        return MasonryNode::empty(cx.declared);
                    };
                    MasonryNode::control_leaf($leaf::new((**plan).clone(), cx.skin), cx.declared)
                }
            }
        )+
    };
}

hosted_controls!(
    mount::panel::table::host::Table<'_> => Table, TableLeaf, "Table mount is incomplete";
    mount::Search => Search, SearchLeaf, "Search mount is incomplete";
    mount::panel::tree::host::Tree<'_> => Tree, TreeLeaf, "Tree mount is incomplete";
);

impl NodeControl for Text<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        let content = cx
            .read
            .and_then(|binding| host.ctx.read(binding))
            .and_then(|value| match value {
                ReadValue::Text(value) => Some(value),
                _ => None,
            })
            .or_else(|| self.label.map(|label| host.ctx.ui.resolve(label)))
            .unwrap_or_default();
        host.text_leaf(self, content, cx.skin, cx.declared)
    }
}

/// An unbound meter is an empty track rather than an empty box: that is what
/// the other host has always drawn for it.
/// A bounded window over a subtree taller than itself.
///
/// Both hosts share the neutral window type. This struct handles how
/// Masonry measures, places, and clips its child. It also caches the
/// skin's indicator style for drawing the bar.
pub(crate) struct Viewport {
    bar: Bar,
    pub(in crate::masonry) view: Rc<RefCell<Window>>,
}

impl Viewport {
    pub(crate) const fn new(bar: Bar, view: Rc<RefCell<Window>>) -> Self {
        Self { bar, view }
    }

    pub(crate) fn animating(&self) -> bool {
        self.view.borrow().animating(self.bar)
    }

    pub(crate) fn cursor(&self, hit: &Hit) -> CursorShape {
        self.view.borrow().cursor(hit, self.bar)
    }

    pub(crate) fn indicate(&self, bounds: DrawRect, over: bool, list: &mut DrawListBuilder) {
        self.view.borrow().indicate(bounds, (self.bar, over), list);
    }

    /// Masonry asks the children first, so both offers of the window come at
    /// once: its own gesture, then what the children left.
    pub(crate) fn input(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<f32> {
        let mut view = self.view.borrow_mut();
        let gesture = view.pointer(input, hit, self.bar);
        if gesture == Outcome::IGNORED {
            view.unclaimed(input, hit, self.bar)
        } else {
            gesture
        }
    }

    pub(crate) fn layout(
        &mut self,
        ctx: &mut LayoutCtx<'_>,
        children: &mut [WidgetPod<Node>],
        limits: Limits,
        declared: Size<Length>,
    ) -> Size {
        let size = limits.resolve(declared.width, declared.height, limits.max());
        if let Some(child) = children.first_mut() {
            let empty = self.view.borrow().empty();
            ctx.set_stashed(child, empty);
            if empty {
                return size;
            }
        }
        let horizontal = self.view.borrow().horizontal();
        let limit = if horizontal {
            Size::new(f32::MAX, size.height)
        } else {
            Size::new(size.width, f32::MAX)
        };
        let inner = normalized(Limits::with_compression(
            Size::ZERO,
            limit,
            Size::new(horizontal, !horizontal),
        ));
        let measure = |ctx: &mut LayoutCtx<'_>, child: &mut WidgetPod<Node>| {
            Node::set_child_limits(ctx, child, inner);
            let measured = ctx.run_layout(child, &box_constraints(inner));
            Pt {
                x: measured.width.as_(),
                y: measured.height.as_(),
            }
        };
        let mut view = self.view.borrow_mut();
        if !view.snapping() {
            let rail = self.bar.rail();
            for child in children.iter_mut() {
                Node::set_clear(ctx, child, rail..size.width - rail);
            }
        }
        match children {
            [leading, header, rows] => {
                let before = measure(ctx, leading).y;
                let height = measure(ctx, header).y;
                let remaining = measure(ctx, rows).y;
                let previous = Node::hidden_rows(ctx, rows, None);
                let total = remaining + previous;
                let at = view.section([before, height, total], size.height);
                let hidden = at.clip - at.rows;
                if hidden != previous {
                    Node::hidden_rows(ctx, rows, Some(hidden));
                    ctx.run_layout(rows, &box_constraints(inner));
                }
                ctx.place_child(leading, Point::new(0.0, at.leading.into()));
                ctx.place_child(header, Point::new(0.0, at.header.into()));
                ctx.place_child(rows, Point::new(0.0, at.clip.into()));
            }
            [child] => {
                let at = view.placement(
                    measure(ctx, child),
                    Pt {
                        x: size.width,
                        y: size.height,
                    },
                );
                ctx.place_child(child, Point::new(at.x.into(), at.y.into()));
            }
            _ => unreachable!("one child and an optional section"),
        }
        ctx.set_clip_path(Rect::from_origin_size(
            Point::ORIGIN,
            MasonrySize::new(f64::from(size.width), f64::from(size.height)),
        ));
        size
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Design {
    pub(crate) viewport: DesignViewport,
    pub(crate) fit: Option<FittedViewport>,
}

impl Design {
    fn layout(
        self,
        ctx: &mut LayoutCtx<'_>,
        children: &mut [WidgetPod<Node>],
        limits: Limits,
    ) -> Size {
        let size = limits.max();
        let Some(child) = children.first_mut() else {
            return size;
        };
        ctx.set_stashed(child, self.fit.is_none());
        let Some(fit) = self.fit else {
            ctx.set_clip_path(Rect::ZERO);
            return size;
        };
        let (width, height) = self.viewport.design_size;
        let design = Size::new(width, height);
        let inner = Limits::new(design, design);
        Node::set_child_limits(ctx, child, inner);
        ctx.get_raw_mut(child)
            .1
            .set_transform(affine(fit.transform()));
        ctx.run_layout(child, &box_constraints(inner));
        ctx.place_child(child, Point::ORIGIN);
        let clip = fit.bounds();
        ctx.set_clip_path(Rect::from_origin_size(
            Point::new(clip.x.into(), clip.y.into()),
            MasonrySize::new(clip.w.into(), clip.h.into()),
        ));
        size
    }
}

pub(crate) fn local_point(map: Affine, window: Point) -> Option<Pt> {
    if !map.determinant().is_normal() {
        return None;
    }
    let local = map.inverse() * window;
    let point = Pt {
        x: local.x.as_(),
        y: local.y.as_(),
    };
    (point.x.is_finite() && point.y.is_finite()).then_some(point)
}

pub(crate) enum NodeLayout {
    Design(Design),
    Leaf(Leaf),
    Flex(Flex),
    Measured(Measured, usize),
    Scroll(Viewport),
    Rows(f32),
    Stack,
    Stage(Rc<StageSize>),
}

impl NodeLayout {
    /// A window always answers, because the wheel over it is its own; a leaf
    /// answers only what it says it does.
    pub(crate) fn accepts_input(&self) -> bool {
        matches!(self, Self::Scroll(_)) || matches!(self, Self::Leaf(leaf) if leaf.accepts_input())
    }

    pub(crate) fn accepts_text_input(&self) -> bool {
        matches!(self, Self::Leaf(leaf) if leaf.accepts_text_input())
    }

    /// Draws whatever this node paints over its own children. Only a window
    /// has one: its indicator belongs above the rows it scrolls, not under
    /// them.
    pub(crate) fn indicate(&self, bounds: DrawRect, over: bool, list: &mut DrawListBuilder) {
        match self {
            Self::Scroll(viewport) => viewport.indicate(bounds, over, list),
            Self::Flex(_)
            | Self::Leaf(_)
            | Self::Measured(..)
            | Self::Design(_)
            | Self::Stage(_)
            | Self::Rows(_)
            | Self::Stack => {}
        }
    }

    pub(crate) fn layout(
        &mut self,
        ctx: &mut LayoutCtx<'_>,
        children: &mut [WidgetPod<Node>],
        limits: Limits,
        declared: Size<Length>,
    ) -> Size {
        match self {
            Self::Leaf(leaf) => {
                let intrinsic = leaf.measure(limits);
                limits.resolve(declared.width, declared.height, intrinsic)
            }
            Self::Flex(flex) => {
                let intrinsic = flex.layout(ctx, children, limits);
                limits.resolve(declared.width, declared.height, intrinsic)
            }
            Self::Measured(plan, index) => measured(plan, *index, ctx, children, limits, declared),
            Self::Scroll(viewport) => viewport.layout(ctx, children, limits, declared),
            Self::Design(design) => design.layout(ctx, children, limits),
            Self::Rows(hidden) => {
                let child = &mut children[0];
                Node::set_child_limits(ctx, child, limits);
                let mut size = ctx.run_layout(child, &box_constraints(limits));
                *hidden = hidden.min(size.height.as_());
                size.height = (size.height - f64::from(*hidden)).max(0.0);
                ctx.place_child(child, Point::new(0.0, -f64::from(*hidden)));
                ctx.set_clip_path(Rect::from_origin_size(Point::ORIGIN, size));
                Size::new(size.width.as_(), size.height.as_())
            }
            Self::Stack => stack(ctx, children, limits, declared),
            Self::Stage(size) => stage(ctx, children, size, limits),
        }
    }

    pub(crate) const fn leaf(&mut self) -> Option<&mut Leaf> {
        match self {
            Self::Leaf(leaf) => Some(leaf),
            Self::Flex(_)
            | Self::Measured(..)
            | Self::Scroll(_)
            | Self::Design(_)
            | Self::Stage(_)
            | Self::Rows(_)
            | Self::Stack => None,
        }
    }

    pub(crate) fn reads_pointer(&self) -> bool {
        matches!(self, Self::Leaf(leaf) if leaf.reads_pointer())
    }

    /// Offers a window an input. Every other node leaves it.
    pub(crate) fn scroll(&mut self, input: Input<'_>, hit: &Hit) -> Outcome<f32> {
        match self {
            Self::Scroll(viewport) => viewport.input(input, hit),
            Self::Flex(_)
            | Self::Leaf(_)
            | Self::Measured(..)
            | Self::Design(_)
            | Self::Stage(_)
            | Self::Rows(_)
            | Self::Stack => Outcome::IGNORED,
        }
    }

    /// Whether a window's thumb still has frames to draw, or `None` for a node
    /// that is no window.
    pub(crate) fn thumb_animating(&self) -> Option<bool> {
        match self {
            Self::Scroll(viewport) => Some(viewport.animating()),
            Self::Flex(_)
            | Self::Leaf(_)
            | Self::Measured(..)
            | Self::Design(_)
            | Self::Stage(_)
            | Self::Rows(_)
            | Self::Stack => None,
        }
    }
}

fn stage(
    ctx: &mut LayoutCtx<'_>,
    children: &mut [WidgetPod<Node>],
    stage: &StageSize,
    limits: Limits,
) -> Size {
    let declared = stage.now();
    for (child, shown) in children.iter_mut().zip(stage.shown()) {
        ctx.set_stashed(child, !shown);
    }
    let inner = normalized(limits.width(declared.width).height(declared.height).loose());
    let intrinsic = children
        .iter_mut()
        .zip(stage.in_flow())
        .find_map(|(child, on)| on.then_some(child))
        .map_or(Size::ZERO, |first| {
            Node::set_child_limits(ctx, first, inner);
            let size = ctx.run_layout(first, &box_constraints(inner));
            Size::new(size.width.as_(), size.height.as_())
        });
    let size = limits.resolve(declared.width, declared.height, intrinsic);
    let loose = Limits::new(Size::ZERO, size);
    let shown = children.iter_mut().zip(stage.shown());
    for child in shown.filter_map(|(child, shown)| shown.then_some(child)) {
        Node::set_child_limits(ctx, child, loose);
        ctx.run_layout(child, &box_constraints(loose));
        let at = Node::child_spot(ctx, child).map_or(Point::ORIGIN, |at| {
            Point::new(f64::from(at.x), f64::from(at.y))
        });
        ctx.place_child(child, at);
    }
    size
}

impl Measured {
    pub(in crate::masonry) fn selected(&self, ctx: crate::render::document::Ctx<'_, '_>) -> usize {
        self.measure
            .binding()
            .and_then(|binding| ctx.measure(binding))
            .map_or(0, |value| self.branch(value))
    }
}

/// Lays out the branch that fits and stashes all others. Stashed
/// branches take no box and no input, even when sharing paths with the
/// active branch.
fn measured(
    plan: &Measured,
    index: usize,
    ctx: &mut LayoutCtx<'_>,
    children: &mut [WidgetPod<Node>],
    limits: Limits,
    declared: Size<Length>,
) -> Size {
    let inner = normalized(limits.width(declared.width).height(declared.height));
    let drawn = match plan.measure {
        MeasureSpec::Width => plan.branch(inner.max().width),
        MeasureSpec::Height => plan.branch(inner.max().height),
        MeasureSpec::Read(_) => index,
    };
    let loose = inner.loose();
    let mut intrinsic = Size::ZERO;
    for (index, child) in children.iter_mut().enumerate() {
        ctx.set_stashed(child, index != drawn);
        if index == drawn {
            Node::set_child_limits(ctx, child, loose);
            let size = ctx.run_layout(child, &box_constraints(loose));
            intrinsic = Size::new(size.width.as_(), size.height.as_());
            ctx.place_child(child, Point::ORIGIN);
        }
    }
    limits.resolve(declared.width, declared.height, intrinsic)
}

fn stack(
    ctx: &mut LayoutCtx<'_>,
    children: &mut [WidgetPod<Node>],
    limits: Limits,
    declared: Size<Length>,
) -> Size {
    let inner = normalized(limits.width(declared.width).height(declared.height).loose());
    let intrinsic = children.first_mut().map_or(Size::ZERO, |first| {
        Node::set_child_limits(ctx, first, inner);
        let size = ctx.run_layout(first, &box_constraints(inner));
        Size::new(size.width.as_(), size.height.as_())
    });
    let size = limits.resolve(declared.width, declared.height, intrinsic);
    let exact = Limits::new(size, size);
    for child in children {
        Node::set_child_limits(ctx, child, exact);
        ctx.run_layout(
            child,
            &BoxConstraints::tight(MasonrySize::new(
                f64::from(size.width),
                f64::from(size.height),
            )),
        );
        ctx.place_child(child, Point::ORIGIN);
    }
    size
}

pub(crate) const fn alignment(value: TextAlign) -> Alignment {
    match value {
        TextAlign::Start => Alignment::Start,
        TextAlign::Center => Alignment::Center,
        TextAlign::End => Alignment::End,
    }
}

/// Who answers the pointer over this control.
///
/// The document says whether a leaf can own input. This host narrows
/// that to painted controls. Empty-box controls stay on the engine plan
/// to avoid two recognizers on one pointer. So do the controls that take
/// the focus, because the engine is the one owner of the keys.
pub(crate) fn pointer_owner(owner: InputOwner, spec: &ControlSpec) -> InputOwner {
    if owner == InputOwner::Leaf && (spec.owns_gesture() || leaf_paints(spec)) {
        InputOwner::Leaf
    } else {
        InputOwner::Engine
    }
}

const fn leaf_paints(spec: &ControlSpec) -> bool {
    matches!(
        spec,
        ControlSpec::Button { .. }
            | ControlSpec::Text { .. }
            | ControlSpec::Chip { .. }
            | ControlSpec::NavItem { .. }
            | ControlSpec::SettingsButton
            | ControlSpec::TabLarge {
                side: TabSide::Top,
                ..
            }
    )
}

pub(crate) fn painted<Control, A>(
    control: &Control,
    host: &MasonryHost<'_, A>,
    cx: &Cx<'_>,
) -> MasonryNode<A>
where
    Control: Draws,
    Control::Painter: Retained + 'static,
    A: std::fmt::Debug + Send + 'static,
{
    drawn(control, host, cx, |_| None)
}

/// Mounts a control that draws itself and, once mounted, steps its own data
/// from what the host reads.
pub(crate) fn refreshing<Control, A>(
    control: &Control,
    host: &MasonryHost<'_, A>,
    cx: &Cx<'_>,
) -> MasonryNode<A>
where
    Control: Refresh,
    Control::Painter: Retained + 'static,
    A: std::fmt::Debug + Send + 'static,
{
    drawn(control, host, cx, |reading| {
        control.refresh(reading, cx.read)
    })
}

fn drawn<Control, A>(
    control: &Control,
    host: &MasonryHost<'_, A>,
    cx: &Cx<'_>,
    refresh: impl FnOnce(Reading<'_>) -> Option<DataRefresh<<Control::Painter as ControlPainter>::Data>>,
) -> MasonryNode<A>
where
    Control: Draws,
    Control::Painter: Retained + 'static,
    A: std::fmt::Debug + Send + 'static,
{
    let reading = Reading {
        ctx: host.ctx,
        scope: host.ctx.scope(cx.read),
        skin: cx.skin,
        value: cx.value.as_ref(),
    };
    let Some(data) = control.data(reading) else {
        return MasonryNode::empty(cx.declared);
    };
    let grip = control.grip(cx.skin, &data);
    let index_event = control.index_event();
    let refresh = refresh(reading);
    let refreshes = refresh.is_some();
    let leaf = Painted::pooled(
        control.painter(cx.skin),
        data,
        cx.skin,
        &host.ctx.ui.draw_buffers,
    );
    let leaf = if let Some(refresh) = refresh {
        leaf.refreshing(refresh)
    } else {
        leaf
    };
    let leaf = host.owned(leaf, cx.owner, cx.path, |leaf, path, map_event| {
        leaf.interactive(grip, path, map_event, index_event)
    });
    let mut output = MasonryNode::control_leaf(leaf, cx.declared);
    if refreshes {
        output.watch_snapshot();
    }
    output
}

impl NodeControl for ContextBar<'_> {
    fn leaf<A>(&self, host: &MasonryHost<'_, A>, cx: &Cx<'_>) -> MasonryNode<A>
    where
        A: std::fmt::Debug + Send + 'static,
    {
        painted(self, host, cx)
    }
}

impl Cx<'_> {
    pub(crate) fn mount<A: std::fmt::Debug + Send + 'static>(
        &self,
        host: &MasonryHost<'_, A>,
        spec: &ControlSpec,
    ) -> MasonryNode<A> {
        mount::controls!(host: spec, Mount { cx: self, host })
    }

    pub(crate) fn wire<A: std::fmt::Debug + Send + 'static>(
        &self,
        host: &MasonryHost<'_, A>,
        spec: &ControlSpec,
        output: MasonryNode<A>,
    ) -> MasonryNode<A> {
        mount::controls!(host: spec, Wire { cx: self, host, output })
    }
}

struct Mount<'cx, 'host, 'a, Action> {
    cx: &'cx Cx<'cx>,
    host: &'host MasonryHost<'a, Action>,
}

impl<Action> Mount<'_, '_, '_, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    fn apply<C: NodeControl>(self, control: &C) -> MasonryNode<Action> {
        control.leaf(self.host, self.cx)
    }

    fn painted<C>(self, control: &C) -> MasonryNode<Action>
    where
        C: Draws,
        C::Painter: Retained + 'static,
    {
        painted(control, self.host, self.cx)
    }
}

struct Wire<'host, 'cx, 'a, Action> {
    cx: &'cx Cx<'cx>,
    host: &'host MasonryHost<'a, Action>,
    output: MasonryNode<Action>,
}

impl<Action> Wire<'_, '_, '_, Action>
where
    Action: std::fmt::Debug + Send + 'static,
{
    fn apply<C: NodeControl>(mut self, control: &C) -> MasonryNode<Action> {
        control.wire(self.host, self.cx, &mut self.output);
        self.output
    }

    fn painted<C>(self, _control: &C) -> MasonryNode<Action> {
        self.output
    }
}

#[cfg(test)]
mod owns {
    use kithara_test_utils::kithara;

    use super::{ControlSpec, InputOwner, pointer_owner};
    use crate::{
        ids::{Interner, SourceUri},
        module::{TabSide, VuVerticalStyle},
    };

    fn top_tab() -> ControlSpec {
        let label = Interner::new(16)
            .intern("tab", &SourceUri("owns.ron".to_owned()))
            .expect("a short label interns");
        ControlSpec::TabLarge {
            label,
            side: TabSide::Top,
        }
    }

    #[kithara::test]
    fn a_control_this_host_does_not_paint_is_left_to_the_engine() {
        assert_eq!(
            pointer_owner(
                InputOwner::Leaf,
                &ControlSpec::VuVertical {
                    ticks: false,
                    style: VuVerticalStyle::default(),
                },
            ),
            InputOwner::Engine
        );
    }

    #[kithara::test]
    fn a_control_this_host_paints_keeps_the_leaf_the_document_gave_it() {
        assert_eq!(
            pointer_owner(InputOwner::Leaf, &top_tab()),
            InputOwner::Leaf
        );
        assert_eq!(
            pointer_owner(InputOwner::Leaf, &ControlSpec::PresetSelector),
            InputOwner::Leaf
        );
    }

    #[kithara::test]
    fn an_engine_owned_control_stays_engine_owned() {
        assert_eq!(
            pointer_owner(InputOwner::Engine, &top_tab()),
            InputOwner::Engine
        );
    }
}
