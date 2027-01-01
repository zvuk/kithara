use super::{
    Group, GroupMount, Measured, Modal, Module, PlacedMount, Popover, SplitMount, StageMount,
};
use crate::{
    draw::Transform,
    expand::{Binding, ButtonSpec, ControlSpec, ExpandedNode, HintSpec},
    ids::InternId,
    layout::{Axis, GeometryError},
    module::{HitRegion, MeasureAxis},
    render::{ArtFrame, InputOwner},
    size::SizeSpec,
    skin::ColorRole,
};

/// The presses a pressable declares besides its primary one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Presses {
    pub secondary: bool,
    pub double: bool,
    /// Whether it takes the focus, so that Enter and Space press it.
    pub keys: bool,
}

/// What a mounted node says about itself. A host uses the parts it can show.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct About<'a> {
    pub(super) button: Option<&'a ButtonSpec>,
    pub(super) hint: Option<HintSpec>,
    pub(super) hover: Option<ColorRole>,
}

impl<'a> About<'a> {
    /// The name and the state of a node that is a button.
    #[must_use]
    pub const fn button(&self) -> Option<&'a ButtonSpec> {
        self.button
    }

    #[must_use]
    pub const fn hint(&self) -> Option<&HintSpec> {
        self.hint.as_ref()
    }

    /// The fill behind the node while the pointer is over it.
    #[must_use]
    pub const fn hover(&self) -> Option<ColorRole> {
        self.hover
    }
}

/// Mounts the toolkit-neutral document walk into one host's output tree.
///
/// The facade owns recursion and state-dependent document selection. A host
/// implements only the local layout, paint, and interaction mounting for each
/// node it receives.
pub trait Host {
    /// Complete host output produced for one document node.
    type Output;

    /// Whether a block the document hides is mounted anyway.
    ///
    /// Rebuilding hosts skip hidden blocks at zero cost. Retained hosts
    /// must mount them while hidden, because missing blocks cannot return
    /// without a rebuild. Flows mark block children so retained hosts hide
    /// them like out-of-room children.
    const MOUNTS_HIDDEN: bool = false;

    /// A transformed pressable also places its child in retained widget trees.
    const TRANSFORMS_PRESS_CHILD: bool = false;

    /// Inserts the isolated paint pass at the last participating slot.
    fn composite(&mut self, _id: InternId, _count: usize) -> Option<(usize, Self::Output)> {
        None
    }

    /// Mounts one compiled control leaf.
    ///
    /// `transform` folds every enclosing object pose into this control's
    /// box. Hosts apply it to the neutral draw list, not the toolkit
    /// widget. Only one toolkit rotates widgets, so doing both would differ.
    fn control(
        &mut self,
        path: InternId,
        spec: &ControlSpec,
        read: Option<&Binding>,
        owner: InputOwner,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output;

    /// Gives a mounted node its hover title and, in a host that builds an
    /// accessibility tree, its name and its state.
    fn described(&mut self, output: Self::Output, _about: About<'_>) -> Self::Output {
        output
    }

    /// Mounts a row or column around its already-produced visible children.
    ///
    /// A group with `measure` shows only children whose band fits the
    /// measured room. Other children stay mounted and hidden.
    fn group(&mut self, group: Group<'_>, children: Vec<GroupMount<Self::Output>>) -> Self::Output;

    /// Constrains pointer selection before the subtree takes input.
    fn hit_region(
        &mut self,
        child: Self::Output,
        _path: InternId,
        _transform: Transform,
        _region: Option<&HitRegion>,
        _decorative: bool,
        _hosted: Option<&ExpandedNode>,
    ) -> Self::Output {
        child
    }

    /// Carries a rejected transform to the host admission boundary.
    fn invalid_geometry(&mut self, child: Self::Output, _error: GeometryError) -> Self::Output {
        child
    }

    /// Mounts the interaction owner with the pose of its subtree.
    fn hosted(&mut self, node: &ExpandedNode, child: Self::Output, pose: Transform)
    -> Self::Output;

    /// Mounts artwork in the control box. A pressable takes its size from its child.
    fn illustrated(
        &mut self,
        _path: InternId,
        _frame: ArtFrame,
        _spec: Option<&ControlSpec>,
        _size: Option<SizeSpec>,
        _transform: Transform,
    ) -> Option<Self::Output> {
        None
    }

    /// Routes each keyed subtree through its displayed pose.
    fn layer(&mut self, child: Self::Output, _path: &str) -> Self::Output {
        child
    }

    /// Mounts the branches of a node that draws whichever one fits its room.
    ///
    /// Every branch is mounted because the choice is the layout pass's to make;
    /// the host draws, measures, and drives only the one that stands.
    fn measured(&mut self, plan: Measured, branches: Vec<Self::Output>) -> Self::Output;

    /// Mounts a modal outside flow. While open, the host draws a
    /// window-wide scrim and centers expanded `content` above it.
    /// `content` stays unexpanded for the reason [`Self::popover`] gives.
    fn modal(
        &mut self,
        modal: Modal<'_>,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output;

    /// Mounts one compiled module around its already-produced content.
    fn module(&mut self, module: Module<'_>, content: Option<Self::Output>) -> Self::Output;

    /// Mounts one placement of a stage around the subtree it holds.
    ///
    /// Places the subtree at the placement point. Writable placements can
    /// be dragged. A drag publishes [`Snap::take`] of its final position so
    /// magnets match in both hosts.
    fn placed(&mut self, placement: PlacedMount<'_>, child: Self::Output) -> Self::Output;

    /// Mounts an anchored popover around its produced anchor, and around the
    /// content it expands from `content` if it wants it.
    ///
    /// `content` stays unexpanded because hosts handle closed surfaces
    /// differently. Rebuilding hosts skip hidden work and endpoint reads.
    /// Retained hosts must mount closed content so it can open without a
    /// rebuild.
    fn popover(
        &mut self,
        popover: Popover<'_>,
        anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) -> Self::Output;

    /// Mounts a pressable document node.
    fn pressable(
        &mut self,
        path: InternId,
        presses: Presses,
        owner: InputOwner,
        child: Self::Output,
        size: Option<SizeSpec>,
        transform: Transform,
    ) -> Self::Output;

    /// Mounts a bounded viewport over one taller subtree.
    ///
    /// The document declares the viewport, not scroll travel. Scroll bounds
    /// and wheel steps belong to the host, because only it knows the child
    /// height.
    fn scroll(&mut self, id: InternId, child: Self::Output, size: Option<SizeSpec>)
    -> Self::Output;

    /// Mounts a vertical slot around its already-produced children.
    ///
    /// A slot works like any flow and receives every mounted child. It
    /// shows visible children. Retained hosts hide blocks themselves
    /// instead of the facade dropping them.
    fn slot(
        &mut self,
        children: Vec<GroupMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output;

    /// Mounts a weighted layout split.
    ///
    /// A split with `measure` shows only cells whose band fits the room.
    /// Only layout knows that size, so every cell mounts either way.
    fn split(
        &mut self,
        axis: Axis,
        measure: Option<MeasureAxis>,
        children: Vec<SplitMount<Self::Output>>,
    ) -> Self::Output;

    /// Mounts children that all share one box, in document order.
    ///
    /// Enclosing objects control child positions; the host does not. A
    /// stage without objects stacks its children. Hidden blocks are skipped.
    fn stage(
        &mut self,
        children: Vec<StageMount<Self::Output>>,
        size: Option<SizeSpec>,
    ) -> Self::Output;

    /// Finishes the whole document with host-owned window layers.
    fn window(&mut self, content: Self::Output, resize_edges: bool) -> Self::Output;
}
