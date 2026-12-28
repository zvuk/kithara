use std::collections::BTreeMap;

use crate::{
    compile::CompiledNode,
    draw::Transform,
    engine::Presses,
    expand::{Binding, ControlSpec, ExpandedNode},
    ids::InternId,
    layout::Axis,
    module::{HitRegion, MeasureAxis},
    render::{
        InputOwner,
        document::{
            Ctx, Group, GroupMount, Host, Measured, Modal, Module, PlacedMount, Popover,
            SplitMount, StageMount, render,
        },
    },
    size::SizeSpec,
};

/// Where this frame puts every control the document shows.
///
/// A host that rebuilds its output each frame learns this from the mount
/// itself. Retained hosts re-read endpoints into existing widgets. The document
/// walk computes object poses, so a non-mounting walk pushes them into the
/// existing tree.
///
/// Reuses the mount walk and [`crate::render::document::facade`] arithmetic.
/// Implementing [`Host`] avoids maintaining a second traversal.
#[must_use]
pub(crate) fn placements(node: &CompiledNode, ctx: Ctx<'_, '_>) -> BTreeMap<InternId, Transform> {
    let mut poses = Poses {
        placed: BTreeMap::new(),
    };
    let () = render(node, ctx, &mut poses);
    poses.placed
}

struct Poses {
    placed: BTreeMap<InternId, Transform>,
}

impl Host for &mut Poses {
    type Output = ();

    fn control(
        &mut self,
        path: InternId,
        _spec: &ControlSpec,
        _read: Option<&Binding>,
        _owner: InputOwner,
        _size: Option<SizeSpec>,
        transform: Transform,
    ) {
        self.placed.insert(path, transform);
    }

    fn group(&mut self, _group: Group<'_>, _children: Vec<GroupMount<Self::Output>>) {}

    fn hit_region(
        &mut self,
        (): (),
        path: InternId,
        transform: Transform,
        region: Option<&HitRegion>,
        _decorative: bool,
    ) {
        if region.is_some() {
            self.placed.insert(path, transform);
        }
    }

    fn hosted(&mut self, _node: &ExpandedNode, _child: Self::Output) {}

    fn measured(&mut self, _plan: Measured, _branches: Vec<Self::Output>) {}

    /// Poses the content of an open modal alone, as [`Self::popover`] does.
    fn modal(&mut self, modal: Modal<'_>, content: &mut dyn FnMut(&mut Self) -> Self::Output) {
        if modal.is_open() {
            content(self);
        }
    }

    fn module(&mut self, _module: Module<'_>, _content: Option<Self::Output>) {}

    /// A placement is laid out where its point puts it rather than offset
    /// from where it stands, so there is no pose here to collect.
    fn placed(&mut self, _placement: PlacedMount<'_>, _child: Self::Output) {}

    /// Poses only what the document shows. Hosts can keep closed surface
    /// content mounted. Skipping hidden objects avoids wasted refresh work.
    fn popover(
        &mut self,
        popover: Popover<'_>,
        _anchor: Self::Output,
        content: &mut dyn FnMut(&mut Self) -> Self::Output,
    ) {
        if popover.is_open() {
            content(self);
        }
    }

    fn pressable(
        &mut self,
        _path: InternId,
        _presses: Presses,
        _owner: InputOwner,
        _child: Self::Output,
        _size: Option<SizeSpec>,
    ) {
    }

    fn scroll(&mut self, _id: InternId, _child: Self::Output, _size: Option<SizeSpec>) {}

    fn slot(&mut self, _children: Vec<GroupMount<Self::Output>>, _size: Option<SizeSpec>) {}

    fn split(
        &mut self,
        _axis: Axis,
        _measure: Option<MeasureAxis>,
        _children: Vec<SplitMount<Self::Output>>,
    ) {
    }

    fn stage(&mut self, _children: Vec<StageMount<Self::Output>>, _size: Option<SizeSpec>) {}

    fn window(&mut self, _content: Self::Output, _resize_edges: bool) {}
}
