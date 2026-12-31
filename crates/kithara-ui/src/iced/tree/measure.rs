use iced::{
    Alignment, Element, Event, Length, Padding, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Renderer as _, Shell, Widget as IcedWidget,
        layout::{self, Layout, Node as LayoutNode},
        mouse,
        mouse::Interaction,
        overlay,
        overlay::Group,
        renderer,
        widget::{self, Operation, Tree, tree::Tag},
    },
};

use super::blur_skipped;
use crate::{
    hosts::{
        scroll::Window,
        solve::{self, Distribution, Input, Item, Measure},
        surface::SteppingSurface,
    },
    iced::immediate::{
        self, Retired, WheelSurface, cancel_captures, draw_viewport, input_viewport, overflows,
    },
    interact::{Input as ControlInput, PointerPhase, iced as iced_interact},
    layout::Axis,
    module::MeasureAxis,
    render::{
        Published,
        document::{Band, GroupMount, Measured as Plan},
    },
};

pub(super) struct Flex<'a> {
    pub(super) wheel: Option<WheelSurface<'a>>,
    align: Alignment,
    axis: Axis,
    height: Length,
    width: Length,
    measure: Option<MeasureAxis>,
    padding: Padding,
    child_layouts: Vec<ChildLayout>,
    children: Vec<Element<'a, Published>>,
    spacing: f32,
}

#[derive(Clone, Copy)]
struct ChildLayout {
    band: Band,
    /// Whether the child stands above the flow, taking no slot in it.
    floats: bool,
    declared: Option<Size<Length>>,
    main_minimum: Option<f32>,
    main_maximum: Option<f32>,
    main_weight: Option<f32>,
}

/// The storage one flow keeps between layout passes: which children stood the
/// last time the room was measured, and which slots the solver was given. Both
/// refill in place on each resizing frame when widgets rebuild.
#[derive(Default)]
pub(super) struct State {
    pub(super) surface: Option<(String, Box<SteppingSurface>)>,
    container: Size,
    retired: Retired,
    shown: Vec<bool>,
    slots: Vec<usize>,
}

impl<'a> Flex<'a> {
    pub(super) fn align(mut self, alignment: Alignment) -> Self {
        self.align = alignment;
        self
    }

    pub(super) fn column(
        children: impl IntoIterator<Item = GroupMount<Element<'a, Published>>>,
    ) -> Self {
        Self::mounted(Axis::Vertical, children)
    }

    pub(super) fn column_weighted(
        children: impl IntoIterator<Item = (Element<'a, Published>, Size<Length>, f32, Band)>,
    ) -> Self {
        Self::weighted(Axis::Vertical, children)
    }

    pub(super) fn height(mut self, height: Length) -> Self {
        self.height = height;
        self
    }

    pub(super) const fn measure(mut self, axis: Option<MeasureAxis>) -> Self {
        self.measure = axis;
        self
    }

    fn mounted(
        axis: Axis,
        children: impl IntoIterator<Item = GroupMount<Element<'a, Published>>>,
    ) -> Self {
        Self::with_children(
            axis,
            children.into_iter().map(|child| {
                let layout = ChildLayout {
                    band: child.band,
                    floats: child.floats,
                    declared: None,
                    main_minimum: child.minimum,
                    main_maximum: child.maximum,
                    main_weight: None,
                };
                (child.output, layout)
            }),
        )
    }

    /// The room this flow keeps for itself around its children.
    ///
    /// The flow owns its padding rather than sitting inside a padded container,
    /// so a band is read against the box the document declared. See
    /// `render/masonry/flex.rs`, which reads the same number.
    pub(super) const fn padding(mut self, padding: Padding) -> Self {
        self.padding = padding;
        self
    }

    fn push(mut self, child: Element<'a, Published>, layout: ChildLayout) -> Self {
        let size_hint = layout
            .declared
            .unwrap_or_else(|| child.as_widget().size_hint());

        if !size_hint.is_void() {
            self.width = self.width.enclose(size_hint.width);
            self.height = self.height.enclose(size_hint.height);
        }
        self.children.push(child);
        self.child_layouts.push(layout);

        self
    }

    pub(super) fn row(
        children: impl IntoIterator<Item = GroupMount<Element<'a, Published>>>,
    ) -> Self {
        Self::mounted(Axis::Horizontal, children)
    }

    pub(super) fn row_weighted(
        children: impl IntoIterator<Item = (Element<'a, Published>, Size<Length>, f32, Band)>,
    ) -> Self {
        Self::weighted(Axis::Horizontal, children)
    }

    pub(super) fn spacing(mut self, spacing: f32) -> Self {
        self.spacing = spacing;
        self
    }

    fn weighted(
        axis: Axis,
        children: impl IntoIterator<Item = (Element<'a, Published>, Size<Length>, f32, Band)>,
    ) -> Self {
        Self::with_children(
            axis,
            children
                .into_iter()
                .map(|(child, declared, main_weight, band)| {
                    let layout = ChildLayout {
                        band,
                        floats: false,
                        declared: Some(declared),
                        main_minimum: None,
                        main_maximum: None,
                        main_weight: Some(main_weight),
                    };
                    (child, layout)
                }),
        )
    }

    pub(super) fn width(mut self, width: Length) -> Self {
        self.width = width;
        self
    }

    fn with_children(
        axis: Axis,
        children: impl IntoIterator<Item = (Element<'a, Published>, ChildLayout)>,
    ) -> Self {
        let iterator = children.into_iter();
        let capacity = iterator.size_hint().0;
        let mut flex = Self {
            axis,
            wheel: None,
            measure: None,
            spacing: 0.0,
            padding: Padding::ZERO,
            width: Length::Shrink,
            height: Length::Shrink,
            align: Alignment::Start,
            children: Vec::with_capacity(capacity),
            child_layouts: Vec::with_capacity(capacity),
        };

        for (child, layout) in iterator {
            flex = flex.push(child, layout);
        }

        flex
    }
}

impl<'a> Flex<'a> {
    fn record(&self, limits: &layout::Limits, state: &mut State, trees: &mut [Tree]) {
        state.shown.resize(self.children.len(), true);
        let room = self.measure.map(|axis| match axis {
            MeasureAxis::Width => limits.max().width,
            MeasureAxis::Height => limits.max().height,
        });
        for (index, shown) in state.shown.iter_mut().enumerate() {
            let visible = room.is_none_or(|room| self.child_layouts[index].band.stands(room));
            if *shown && !visible {
                cancel_captures(&mut trees[index], &mut state.retired);
                trees[index] = Tree::new(&self.children[index]);
            }
            *shown = visible;
        }
        state.slots.clear();
        state.slots.extend(
            state
                .shown
                .iter()
                .zip(&self.child_layouts)
                .enumerate()
                .filter_map(|(index, (on, child))| (*on && !child.floats).then_some(index)),
        );
    }

    fn shown<'t>(
        &'t self,
        tree: &'t Tree,
        layout: Layout<'t>,
    ) -> impl Iterator<Item = (&'t Element<'a, Published>, &'t Tree, Layout<'t>)> {
        let stood = stood(&tree.state, self.children.len());
        self.children
            .iter()
            .zip(&tree.children)
            .zip(layout.children())
            .enumerate()
            .filter_map(move |(index, ((child, state), bounds))| {
                standing(stood, index).then_some((child, state, bounds))
            })
    }

    fn shown_mut<'t>(
        &'t mut self,
        tree: &'t mut Tree,
        layout: Layout<'t>,
    ) -> impl DoubleEndedIterator<Item = (&'t mut Element<'a, Published>, &'t mut Tree, Layout<'t>)>
    {
        let Tree {
            state, children, ..
        } = tree;
        let stood = stood(state, self.children.len());
        self.children
            .iter_mut()
            .zip(children)
            .zip(layout.children())
            .enumerate()
            .filter_map(move |(index, ((child, state), bounds))| {
                standing(stood, index).then_some((child, state, bounds))
            })
    }
}

fn fitted_padding(padding: Padding, room: Size) -> Padding {
    let left = padding.left.min(room.width);
    let top = padding.top.min(room.height);
    Padding {
        top,
        right: padding.right.min(room.width - left),
        bottom: padding.bottom.min(room.height - top),
        left,
    }
}

pub(in crate::iced) fn visible_children<'a>(
    tag: Tag,
    state: &'a widget::tree::State,
    children: &'a mut [Tree],
) -> impl Iterator<Item = &'a mut Tree> {
    let drawn = (tag == Tag::of::<Drawn>()).then(|| state.downcast_ref::<Drawn>().drawn);
    let shown = (tag == Tag::of::<State>())
        .then(|| stood(state, children.len()))
        .flatten();
    children
        .iter_mut()
        .enumerate()
        .filter_map(move |(index, child)| {
            (drawn.is_none_or(|active| active == index) && standing(shown, index)).then_some(child)
        })
}

pub(super) fn opened(tree: &mut Tree) -> bool {
    let mut changed = immediate::opened(tree);
    for child in visible_children(tree.tag, &tree.state, &mut tree.children) {
        changed |= opened(child);
    }
    changed
}

pub(super) fn retired(tree: &mut Tree, pending: &mut Retired) {
    if tree.tag == Tag::of::<State>() {
        pending.append(&mut tree.state.downcast_mut::<State>().retired);
    } else if tree.tag == Tag::of::<Drawn>() {
        pending.append(&mut tree.state.downcast_mut::<Drawn>().retired);
    }
    if immediate::viewport_window(tree).is_some_and(Window::empty) {
        cancel_captures(tree, pending);
    }
    for child in &mut tree.children {
        retired(child, pending);
    }
}

/// Returns the last layout record, or `None` if child counts differ. Unlaid
/// flows show all children, so missing data means every child.
fn stood(state: &widget::tree::State, count: usize) -> Option<&[bool]> {
    let shown = &state.downcast_ref::<State>().shown;
    (shown.len() == count).then_some(shown.as_slice())
}

fn standing(stood: Option<&[bool]>, index: usize) -> bool {
    stood.is_none_or(|shown| shown[index])
}

impl IcedWidget<Published, Theme, Renderer> for Flex<'_> {
    fn children(&self) -> Vec<Tree> {
        self.children.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.children);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let Some(traversal) = draw_viewport(tree, layout.bounds(), viewport) else {
            return;
        };
        let mut layered = false;
        for (child, tree, layout) in self.shown(tree, layout) {
            if let Some(area) = draw_viewport(tree, layout.bounds(), &traversal) {
                let widget = child.as_widget();
                let draw = |renderer: &mut Renderer| {
                    widget.draw(tree, renderer, theme, style, layout, cursor, &area);
                };
                layered = layered || overflows(tree, None);
                if layered {
                    renderer.with_layer(*viewport, draw);
                } else {
                    draw(renderer);
                }
            }
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let limits = match self.axis {
            Axis::Horizontal => *limits,
            Axis::Vertical => limits.max_width(f32::INFINITY),
        };
        let Tree {
            state,
            children: trees,
            ..
        } = tree;
        let state = state.downcast_mut::<State>();
        let path = self.wheel.as_ref().map(|wheel| &wheel.path);
        if state.surface.as_ref().map(|(id, _)| id) != path {
            state.surface = path.map(|id| (id.clone(), Box::default()));
        }
        self.record(&limits, state, trees);
        let State { shown, slots, .. } = &*state;
        let padding = fitted_padding(self.padding, limits.max());
        let solver_limits = limits.into();
        let items = slots
            .iter()
            .map(|slot| {
                let child = &self.child_layouts[*slot];
                let declared = child
                    .declared
                    .unwrap_or_else(|| self.children[*slot].as_widget().size());
                child.main_weight.map_or_else(
                    || Item::new(declared.into(), child.main_minimum, child.main_maximum),
                    |weight| Item::weighted(declared.into(), weight),
                )
            })
            .collect::<Vec<Item>>();
        let mut measure = IcedMeasure {
            slots,
            trees,
            renderer,
            children: &mut self.children,
            child_layouts: &self.child_layouts,
            nodes: vec![layout::Node::default(); shown.len()],
        };
        let Distribution {
            size,
            items: placements,
        } = solve::resolve(
            Input {
                items,
                axis: self.axis,
                limits: &solver_limits,
                width: self.width.into(),
                height: self.height.into(),
                padding: padding.into(),
                spacing: self.spacing,
                align_items: self.align.into(),
            },
            &mut measure,
        );
        let mut nodes = measure.nodes;

        for (slot, placement) in slots.iter().zip(placements) {
            nodes[*slot].move_to_mut(placement.offset);
        }

        let size = size.into();
        state.container = limits.resolve(Length::Fill, Length::Fill, size);
        layout::Node::with_children(size, nodes)
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> Interaction {
        let state = tree.state.downcast_ref::<State>();
        self.shown(tree, layout)
            .map(|(child, tree, layout)| {
                child
                    .as_widget()
                    .mouse_interaction(tree, layout, cursor, viewport, renderer)
            })
            .max()
            .filter(|hand| *hand != Interaction::None)
            .or_else(|| {
                let (_, surface) = state.surface.as_ref()?;
                let hit = crate::interact::iced::hit(layout.bounds(), cursor);
                Some(surface.cursor(&hit).into())
            })
            .unwrap_or_default()
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let retired = &mut tree.state.downcast_mut::<State>().retired;
        operation.custom(None, layout.bounds(), retired);
        operation.container(None, layout.bounds());
        operation.traverse(&mut |operation| {
            for (child, state, layout) in self.shown_mut(tree, layout) {
                child
                    .as_widget_mut()
                    .operate(state, layout, renderer, operation);
            }
        });
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, Published, Theme, Renderer>> {
        let state = tree.state.downcast_ref::<State>();
        if state.surface.as_ref().is_some_and(|(_, s)| s.editing()) {
            let surface = &mut tree.state.downcast_mut::<State>().surface.as_mut()?.1;
            return Some(self.wheel.as_ref()?.editor(
                surface,
                layout.bounds() + translation,
                *viewport + translation,
            ));
        }
        let floating: Vec<_> = self
            .shown_mut(tree, layout)
            .filter_map(|(child, tree, layout)| {
                child
                    .as_widget_mut()
                    .overlay(tree, layout, renderer, viewport, translation)
            })
            .collect();
        (!floating.is_empty()).then(|| Group::with_children(floating).overlay())
    }

    fn size(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn size_hint(&self) -> Size<Length> {
        Size::new(self.width, self.height)
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(State::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<State>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let input = iced_interact::input_at(event, cursor);
        let press = matches!(input, Some(ControlInput::Pointer(pointer)) if pointer.phase == PointerPhase::Down);
        let container = tree.state.downcast_ref::<State>().container;
        let keys = matches!(
            input,
            Some(ControlInput::KeyPressed { .. } | ControlInput::KeyReleased { .. })
        );
        if (press || keys) && !Rectangle::new(layout.position(), container).intersects(viewport) {
            blur_skipped(tree, shell);
            return;
        }
        let traversal = input_viewport(tree, layout.bounds(), *viewport, input);
        let children = self.shown_mut(tree, layout);
        let deliver =
            |(child, tree, layout): (&mut Element<'_, Published>, &mut Tree, Layout<'_>)| {
                if press && shell.is_event_captured() {
                    blur_skipped(tree, shell);
                    return;
                }
                let area = input_viewport(tree, layout.bounds(), traversal, input);
                child.as_widget_mut().update(
                    tree, event, layout, cursor, renderer, clipboard, shell, &area,
                );
            };
        if press {
            children.rev().for_each(deliver);
        } else {
            children.for_each(deliver);
        }
        if !shell.is_event_captured()
            && let Some(wheel) = &self.wheel
            && let Some((_, surface)) = &mut tree.state.downcast_mut::<State>().surface
        {
            wheel.dispatch(surface, event, layout.bounds(), cursor, shell);
        }
    }
}

impl<'a> From<Flex<'a>> for Element<'a, Published> {
    fn from(flex: Flex<'a>) -> Self {
        Self::new(flex)
    }
}

impl From<solve::Point> for iced::Point {
    fn from(point: solve::Point) -> Self {
        Self::new(point.x, point.y)
    }
}

impl<T, U> From<Size<T>> for solve::Size<U>
where
    U: From<T>,
{
    fn from(size: Size<T>) -> Self {
        Self::new(U::from(size.width), U::from(size.height))
    }
}

impl<T, U> From<solve::Size<T>> for Size<U>
where
    U: From<T>,
{
    fn from(size: solve::Size<T>) -> Self {
        Self::new(U::from(size.width), U::from(size.height))
    }
}

impl From<layout::Limits> for solve::Limits {
    fn from(limits: layout::Limits) -> Self {
        Self::with_compression(
            limits.min().into(),
            limits.max().into(),
            limits.compression().into(),
        )
    }
}

impl From<solve::Limits> for layout::Limits {
    fn from(limits: solve::Limits) -> Self {
        Self::with_compression(
            limits.min().into(),
            limits.max().into(),
            limits.compression().into(),
        )
    }
}

struct IcedMeasure<'a, 'element> {
    renderer: &'a Renderer,
    child_layouts: &'a [ChildLayout],
    children: &'a mut [Element<'element, Published>],
    trees: &'a mut [Tree],
    slots: &'a [usize],
    nodes: Vec<layout::Node>,
}

impl Measure for IcedMeasure<'_, '_> {
    fn measure(&mut self, index: usize, limits: &solve::Limits) -> solve::Size {
        let slot = self.slots[index];
        let declared: Option<solve::Size<solve::Length>> =
            self.child_layouts[slot].declared.map(Into::into);
        let child_limits =
            declared.map(|declared| limits.width(declared.width).height(declared.height).loose());
        let child_limits = child_limits.unwrap_or(*limits).into();
        let node = self.children[slot].as_widget_mut().layout(
            &mut self.trees[slot],
            self.renderer,
            &child_limits,
        );
        let intrinsic = node.size().into();
        let size = declared.map_or_else(
            || intrinsic,
            |declared| {
                limits
                    .width(declared.width)
                    .height(declared.height)
                    .resolve(declared.width, declared.height, intrinsic)
            },
        );
        self.nodes[slot] = node;
        size
    }
}

/// The branches of a node that draws whichever one fits its room.
///
/// Every branch is mounted because layout picks the active one. Only that
/// branch is measured, drawn, and driven. Others keep empty nodes to hold slot
/// positions.
pub(super) struct Measured<'a> {
    plan: Plan,
    size: Size<Length>,
    branches: Vec<Element<'a, Published>>,
}

#[derive(Default)]
struct Drawn {
    drawn: usize,
    retired: Retired,
}

impl<'a> Measured<'a> {
    pub(super) fn new(
        branches: Vec<Element<'a, Published>>,
        plan: Plan,
        size: Size<Length>,
    ) -> Self {
        Self {
            plan,
            size,
            branches,
        }
    }

    fn drawn(&self, tree: &Tree) -> usize {
        tree.state
            .downcast_ref::<Drawn>()
            .drawn
            .min(self.branches.len().saturating_sub(1))
    }

    fn pick(&self, room: Size) -> usize {
        let value = match self
            .plan
            .measure
            .axis()
            .expect("iced resolves model reads during expansion")
        {
            MeasureAxis::Width => room.width,
            MeasureAxis::Height => room.height,
        };
        self.plan
            .branch(value)
            .min(self.branches.len().saturating_sub(1))
    }
}

impl IcedWidget<Published, Theme, Renderer> for Measured<'_> {
    fn children(&self) -> Vec<Tree> {
        self.branches.iter().map(Tree::new).collect()
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(&self.branches);
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let drawn = self.drawn(tree);
        let Some(bounds) = layout.children().nth(drawn) else {
            return;
        };
        self.branches[drawn].as_widget().draw(
            &tree.children[drawn],
            renderer,
            theme,
            style,
            bounds,
            cursor,
            viewport,
        );
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let limits = limits.width(self.size.width).height(self.size.height);
        let drawn = self.pick(limits.max());
        let previous = self.drawn(tree);
        if previous != drawn {
            let state = tree.state.downcast_mut::<Drawn>();
            cancel_captures(&mut tree.children[previous], &mut state.retired);
            tree.children[previous] = Tree::new(&self.branches[previous]);
            state.drawn = drawn;
        }

        let mut nodes = vec![LayoutNode::default(); self.branches.len()];
        let node = self.branches[drawn].as_widget_mut().layout(
            &mut tree.children[drawn],
            renderer,
            &limits,
        );
        let size = limits.resolve(self.size.width, self.size.height, node.size());
        nodes[drawn] = node;
        LayoutNode::with_children(size, nodes)
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> Interaction {
        let drawn = self.drawn(tree);
        layout
            .children()
            .nth(drawn)
            .map_or_else(Interaction::default, |bounds| {
                self.branches[drawn].as_widget().mouse_interaction(
                    &tree.children[drawn],
                    bounds,
                    cursor,
                    viewport,
                    renderer,
                )
            })
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        let retired = &mut tree.state.downcast_mut::<Drawn>().retired;
        operation.custom(None, layout.bounds(), retired);
        let drawn = self.drawn(tree);
        let Some(bounds) = layout.children().nth(drawn) else {
            return;
        };
        operation.container(None, layout.bounds());
        let child = self.branches[drawn].as_widget_mut();
        let state = &mut tree.children[drawn];
        operation.traverse(&mut |op| child.operate(state, bounds, renderer, op));
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Published, Theme, Renderer>> {
        let drawn = self.drawn(tree);
        let bounds = layout.children().nth(drawn)?;
        self.branches[drawn].as_widget_mut().overlay(
            &mut tree.children[drawn],
            bounds,
            renderer,
            viewport,
            translation,
        )
    }

    fn size(&self) -> Size<Length> {
        self.size
    }

    fn state(&self) -> widget::tree::State {
        widget::tree::State::new(Drawn::default())
    }

    fn tag(&self) -> Tag {
        Tag::of::<Drawn>()
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Published>,
        viewport: &Rectangle,
    ) {
        let drawn = self.drawn(tree);
        let Some(bounds) = layout.children().nth(drawn) else {
            return;
        };
        self.branches[drawn].as_widget_mut().update(
            &mut tree.children[drawn],
            event,
            bounds,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
}

impl<'a> From<Measured<'a>> for Element<'a, Published> {
    fn from(measured: Measured<'a>) -> Self {
        Self::new(measured)
    }
}

#[cfg(test)]
pub(super) fn width_switch(
    branches: [Element<'_, Published>; 2],
    threshold: f32,
    edge: Length,
) -> Element<'_, Published> {
    let plan = Plan {
        measure: MeasureAxis::Width.into(),
        size: crate::size::SizeSpec::FILL,
        steps: vec![threshold],
    };
    Measured::new(branches.into(), plan, Size::new(edge, edge)).into()
}

#[cfg(test)]
mod tests {
    use iced::{
        advanced::{layout::Limits, widget::tree::Tag},
        widget::{Space, container},
    };
    use kithara_test_utils::kithara;

    use super::{
        Alignment, Band, Element, Flex, GroupMount, IcedWidget, Layout, Length, MeasureAxis,
        Measured, Operation, Padding, Plan, Published, Rectangle, Renderer, Size, State, Theme,
        Tree, widget,
    };
    use crate::{iced::testing::headless_renderer as renderer, size::SizeSpec};

    mod consts {
        pub(super) const GAP: f32 = 4.0;
    }

    fn mounted(
        child: Element<'static, Published>,
        band: Band,
    ) -> GroupMount<Element<'static, Published>> {
        GroupMount {
            band,
            block: None,
            minimum: None,
            maximum: None,
            floats: false,
            output: child,
        }
    }

    fn cell(width: f32) -> Element<'static, Published> {
        Space::new().width(width).height(20.0).into()
    }

    fn portion(weight: u16) -> Element<'static, Published> {
        Space::new()
            .width(Length::FillPortion(weight))
            .height(Length::Fill)
            .into()
    }

    fn bar() -> Flex<'static> {
        Flex::row([
            mounted(cell(10.0), Band::ALWAYS),
            mounted(cell(20.0), Band::new(440.0, None)),
            mounted(cell(30.0), Band::new(350.0, None)),
        ])
        .spacing(consts::GAP)
        .align(Alignment::Center)
        .width(Length::Fill)
        .height(Length::Fixed(42.0))
        .measure(Some(MeasureAxis::Width))
    }

    fn tree_for(flex: &Flex<'_>) -> Tree {
        Tree {
            tag: Tag::of::<State>(),
            state: IcedWidget::<Published, Theme, Renderer>::state(flex),
            children: IcedWidget::<Published, Theme, Renderer>::children(flex),
        }
    }

    fn lay_out(flex: &mut Flex<'_>, tree: &mut Tree, room: f32) -> (Size, Vec<(f32, f32)>) {
        let node = flex.layout(
            tree,
            &renderer(),
            &Limits::new(Size::ZERO, Size::new(room, 42.0)),
        );
        let boxes = Layout::new(&node)
            .children()
            .map(|child| (child.bounds().x, child.bounds().width))
            .collect();
        (node.size(), boxes)
    }

    #[kithara::test]
    fn a_measuring_row_gives_its_cells_the_portions_a_plain_row_gives() {
        let room = 400.0;
        let mut measuring = Flex::row([
            mounted(portion(1), Band::ALWAYS),
            mounted(portion(3), Band::ALWAYS),
            mounted(portion(4), Band::new(900.0, None)),
        ])
        .width(Length::Fill)
        .height(Length::Fixed(42.0))
        .measure(Some(MeasureAxis::Width));
        let mut plain = Flex::row([
            mounted(portion(1), Band::ALWAYS),
            mounted(portion(3), Band::ALWAYS),
        ])
        .width(Length::Fill)
        .height(Length::Fixed(42.0));
        let mut measuring_tree = tree_for(&measuring);
        let mut plain_tree = tree_for(&plain);

        let (_, measured) = lay_out(&mut measuring, &mut measuring_tree, room);
        let (_, laid_out) = lay_out(&mut plain, &mut plain_tree, room);

        assert_eq!(laid_out, vec![(0.0, 100.0), (100.0, 300.0)]);
        assert_eq!(
            measured,
            vec![(0.0, 100.0), (100.0, 300.0), (0.0, 0.0)],
            "the cell waiting for a room the bar does not have takes none of it",
        );
    }

    #[kithara::test]
    fn a_cell_appears_at_its_own_threshold() {
        let mut flex = bar();
        let mut tree = tree_for(&flex);

        let (_, narrow) = lay_out(&mut flex, &mut tree, 300.0);
        let (_, wide) = lay_out(&mut flex, &mut tree, 500.0);

        assert_eq!(narrow, vec![(0.0, 10.0), (0.0, 0.0), (0.0, 0.0)]);
        assert_eq!(wide, vec![(0.0, 10.0), (14.0, 20.0), (38.0, 30.0)]);
    }

    #[kithara::test]
    fn a_hidden_cell_charges_no_gap() {
        let mut flex = bar();
        let mut tree = tree_for(&flex);

        let (_, boxes) = lay_out(&mut flex, &mut tree, 400.0);

        assert_eq!(boxes, vec![(0.0, 10.0), (0.0, 0.0), (14.0, 30.0)]);
    }

    #[kithara::test]
    fn widget_operations_visit_only_laid_out_cells() {
        #[derive(Default)]
        struct Visit(Vec<widget::Id>);

        impl Operation for Visit {
            fn container(&mut self, id: Option<&widget::Id>, _bounds: Rectangle) {
                self.0.extend(id.cloned());
            }

            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
                operate(self);
            }
        }

        let always = widget::Id::new("always");
        let wide = widget::Id::new("wide");
        let mut flex = Flex::row([
            mounted(
                container(cell(10.0)).id(always.clone()).into(),
                Band::ALWAYS,
            ),
            mounted(
                container(cell(20.0)).id(wide.clone()).into(),
                Band::new(440.0, None),
            ),
        ])
        .measure(Some(MeasureAxis::Width));
        let mut tree = tree_for(&flex);
        let renderer = renderer();

        for (width, expected) in [(400.0, vec![always.clone()]), (500.0, vec![always, wide])] {
            let node = flex.layout(
                &mut tree,
                &renderer,
                &Limits::new(Size::ZERO, Size::new(width, 42.0)),
            );
            let mut visit = Visit::default();
            flex.operate(&mut tree, Layout::new(&node), &renderer, &mut visit);
            assert_eq!(visit.0, expected);
        }
    }

    #[kithara::test]
    fn a_pass_that_reveals_some_cells_leaves_the_order_it_found() {
        let mut flex = bar();
        let mut tree = tree_for(&flex);

        lay_out(&mut flex, &mut tree, 400.0);
        let (_, boxes) = lay_out(&mut flex, &mut tree, 500.0);

        assert_eq!(boxes, vec![(0.0, 10.0), (14.0, 20.0), (38.0, 30.0)]);
    }

    #[kithara::test]
    fn a_band_hands_the_line_over_at_the_number_it_ends_on() {
        let mut flex = Flex::row([
            mounted(cell(10.0), Band::new(0.0, Some(350.0))),
            mounted(cell(30.0), Band::new(350.0, None)),
        ])
        .spacing(consts::GAP)
        .align(Alignment::Center)
        .width(Length::Fill)
        .height(Length::Fixed(42.0))
        .measure(Some(MeasureAxis::Width));
        let mut tree = tree_for(&flex);

        let (_, below) = lay_out(&mut flex, &mut tree, 349.0);
        let (_, reached) = lay_out(&mut flex, &mut tree, 350.0);

        assert_eq!(
            below,
            vec![(0.0, 10.0), (0.0, 0.0)],
            "349 is still the strip"
        );
        assert_eq!(reached, vec![(0.0, 0.0), (0.0, 30.0)], "350 is the wave");
    }

    #[kithara::test]
    fn a_threshold_is_read_against_the_declared_box() {
        let mut flex = bar().padding(Padding::ZERO.left(30.0).right(30.0));
        let mut tree = tree_for(&flex);

        let (size, boxes) = lay_out(&mut flex, &mut tree, 360.0);

        assert_eq!(size, Size::new(360.0, 42.0), "the box it answers");
        assert_eq!(boxes[2].1, 30.0, "360 reaches 350 before padding is spent");
    }

    fn measured(axis: MeasureAxis) -> Measured<'static> {
        let branch = || Element::<Published>::from(Space::new());
        Measured::new(
            vec![branch(), branch(), branch()],
            Plan {
                measure: axis.into(),
                steps: vec![100.0, 200.0],
                size: SizeSpec::FILL,
            },
            Size::new(Length::Fill, Length::Fill),
        )
    }

    #[kithara::test]
    fn the_room_picks_the_branch_by_its_own_axis() {
        let wide = Size::new(250.0, 10.0);

        assert_eq!(measured(MeasureAxis::Width).pick(wide), 2);
        assert_eq!(measured(MeasureAxis::Height).pick(wide), 0);
    }
}
