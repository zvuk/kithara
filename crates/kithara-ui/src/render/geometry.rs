//! The placed geometry of one source document layout, as the preview draws it.
//!
//! A source host places its document once layout settles. It exports
//! split and module rectangles in viewport coordinates. The preview
//! reads only this data, so drawn bounds match the real layout.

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
/// Holds the layout placed by the source host. Previews show real
/// placed bounds, including constraints, minimums, and the active
/// branch, instead of raw declared shares.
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

    /// Projects placed rectangles into the source viewport's unit square.
    /// Subtracts the source origin and scales by the viewport size.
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
