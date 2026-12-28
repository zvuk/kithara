use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use masonry::{
    core::WidgetId,
    kurbo::{Affine, Point, Rect as MasonryRect},
};

use crate::{
    draw::{Pt, Rect},
    masonry::widgets::{draw_rect, mount::local_point},
};

/// The root updates this shared box after scrolling because Masonry sends no widget callback.
pub(crate) struct NodeBox {
    pub(crate) area: SharedRect,
    pub(crate) map: Cell<Affine>,
    pub(crate) local: Cell<MasonryRect>,
    pub(crate) node: WidgetId,
    /// Whether the node stands in a surface, above every viewport of the page.
    pub(in crate::masonry) floats: Cell<bool>,
    /// Ancestor viewports and their local rail widths.
    pub(in crate::masonry) viewports: RefCell<Vec<(Rc<Self>, f64)>>,
}

pub(in crate::masonry) type SharedRect = Rc<Cell<MasonryRect>>;

impl NodeBox {
    pub(in crate::masonry) fn new(node: WidgetId) -> Self {
        Self {
            node,
            area: Rc::default(),
            map: Cell::new(Affine::IDENTITY),
            local: Cell::new(MasonryRect::ZERO),
            floats: Cell::default(),
            viewports: RefCell::default(),
        }
    }

    pub(crate) fn clip(&self, outer: Option<MasonryRect>) -> Option<MasonryRect> {
        self.viewports
            .borrow()
            .iter()
            .map(|(viewport, rail)| {
                let local = viewport.local.get();
                let inset = rail.min(local.width() / 2.0);
                let map = viewport.map.get();
                map.transform_rect_bbox(local.inset((-inset, 0.0)))
            })
            .chain(outer)
            .reduce(|visible, clip| visible.intersect(clip))
    }

    pub(crate) fn point(&self, window: Pt) -> Option<Pt> {
        local_point(self.map.get(), Point::new(window.x.into(), window.y.into()))
    }

    /// The part of the box that the viewports around it leave visible.
    pub(crate) fn shown(&self) -> MasonryRect {
        let bounds = self.area.get();
        self.clip(None)
            .map_or(bounds, |clip| bounds.intersect(clip))
    }

    /// Whether the node is visible at this point.
    pub(crate) fn shows(&self, at: Pt) -> bool {
        self.shown().contains(Point::new(at.x.into(), at.y.into()))
    }

    pub(crate) fn window_rect(&self, rect: Rect) -> Rect {
        let rect = MasonryRect::new(
            rect.x.into(),
            rect.y.into(),
            (rect.x + rect.w).into(),
            (rect.y + rect.h).into(),
        );
        draw_rect(self.map.get().transform_rect_bbox(rect))
    }
}
