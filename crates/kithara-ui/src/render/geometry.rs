//! The placed geometry of one source document layout, as the preview draws it.
//!
//! A source host places its document once its layout settles; the rectangles it
//! answers for the split and module nodes it mounted are the geometry here, in
//! the coordinates its own viewport stands in. The preview consumes this and
//! nothing else, so the boundary it draws is the boundary the document layout
//! really placed.

use crate::draw::Rect;

/// What kind of document node a placed area stands for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum AreaKind {
    Split,
    Module,
}

/// One rectangle the source document layout placed, in source coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct PlacedArea {
    pub kind: AreaKind,
    pub bounds: Rect,
}

impl PlacedArea {
    #[must_use]
    pub const fn new(kind: AreaKind, bounds: Rect) -> Self {
        Self { kind, bounds }
    }
}

/// The solved geometry of one source document layout: the viewport it was
/// placed in, and the split and module rectangles that layout stands in.
///
/// This is the shared layout answer as the source host placed it, so a preview
/// drawn from it shows the boundary the document layout really placed -
/// constraints, minimums, and the branch the source viewport selected among
/// them - rather than the shares the document declared.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct LayoutGeometry {
    /// The viewport the source layout was solved for, in source coordinates.
    pub viewport: Rect,
    /// The placed split and module rectangles, in source coordinates.
    pub areas: Vec<PlacedArea>,
}

impl LayoutGeometry {
    #[must_use]
    pub fn new(viewport: Rect, areas: Vec<PlacedArea>) -> Self {
        Self { viewport, areas }
    }

    /// The placed rectangles projected into the unit square of the source
    /// viewport: the source origin is taken out of them, and they are scaled
    /// to the viewport they were placed in.
    ///
    /// A viewport with no width or no height has no unit square to project
    /// into, so it projects nothing rather than dividing by zero.
    pub fn normalized(&self) -> impl Iterator<Item = (AreaKind, Rect)> + '_ {
        let viewport = self.viewport;
        let areas = if viewport.w > 0.0 && viewport.h > 0.0 {
            self.areas.as_slice()
        } else {
            &[]
        };
        areas.iter().map(move |area| {
            (
                area.kind,
                Rect {
                    x: (area.bounds.x - viewport.x) / viewport.w,
                    y: (area.bounds.y - viewport.y) / viewport.h,
                    w: area.bounds.w / viewport.w,
                    h: area.bounds.h / viewport.h,
                },
            )
        })
    }
}
