use std::collections::BTreeMap;

use crate::{
    draw::Transform,
    engine::Presses,
    expand::{Binding, ControlSpec, ExpandedNode},
    ids::InternId,
    layout::{Axis, GeometryError},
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

pub(crate) type Placements = BTreeMap<InternId, Transform>;

/// Collects one complete revision before the retained tree changes.
pub(crate) fn placements(ctx: Ctx<'_, '_>) -> Result<Placements, GeometryError> {
    let mut poses = Poses::default();
    if ctx.ui.driven {
        let () = render(&ctx.ui.root, ctx, &mut poses);
    }
    poses.error.map_or(Ok(poses.placed), Err)
}

#[derive(Default)]
struct Poses {
    placed: Placements,
    error: Option<GeometryError>,
}

impl Host for &mut Poses {
    type Output = ();
    const TRANSFORMS_PRESS_CHILD: bool = true;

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
        _hosted: Option<&ExpandedNode>,
    ) {
        if region.is_some() {
            self.placed.insert(path, transform);
        }
    }

    fn hosted(&mut self, _: &ExpandedNode, _: Self::Output, _: Transform) {}

    fn invalid_geometry(&mut self, (): (), error: GeometryError) {
        self.error = Some(error);
    }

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
        path: InternId,
        _presses: Presses,
        _owner: InputOwner,
        _child: Self::Output,
        _size: Option<SizeSpec>,
        transform: Transform,
    ) {
        self.placed.insert(path, transform);
    }

    fn scroll(
        &mut self,
        _id: InternId,
        _child: Self::Output,
        _section: Option<[Self::Output; 2]>,
        _size: Option<SizeSpec>,
    ) {
    }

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
