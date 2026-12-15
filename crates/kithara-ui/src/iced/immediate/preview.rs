use std::cell::RefCell;

use iced::{
    Color, Element, Length, Point, Rectangle, Renderer, Size, Theme,
    mouse::Cursor,
    widget::{
        Canvas,
        canvas::{self, Geometry, Stroke},
    },
};

use crate::{
    iced::immediate::cache::Cache,
    render::{
        Skin,
        geometry::{AreaKind, LayoutGeometry},
        theme::RenderPalette,
    },
    skin::LayoutPreviewSkin,
};

/// Small canvas representation of solved split and module geometry.
#[derive(bon::Builder)]
#[non_exhaustive]
pub struct LayoutPreview<'a> {
    layout: &'a LayoutGeometry,
    skin: &'a Skin,
}

impl LayoutPreview<'_> {
    #[must_use]
    pub fn view<Message: 'static>(self) -> Element<'static, Message> {
        Canvas::new(Preview {
            geometry: PreviewGeometry::new(self.layout),
            metrics: self.skin.layout_preview,
            palette: *self.skin.palette,
        })
        .width(Length::Fill)
        .height(Length::Fixed(self.skin.layout_preview.height))
        .into()
    }
}

struct Preview {
    metrics: LayoutPreviewSkin,
    geometry: PreviewGeometry,
    palette: RenderPalette,
}

/// What the preview keeps between frames: the tessellated picture and the
/// layout it was built from, so it is rebuilt only when the layout moves.
struct PreviewState {
    cache: Cache,
    painted: RefCell<Option<(Vec<PreviewArea>, Rectangle)>>,
}

impl Default for PreviewState {
    fn default() -> Self {
        Self {
            cache: crate::iced::immediate::cache::canvas(),
            painted: RefCell::default(),
        }
    }
}

impl<Message> canvas::Program<Message> for Preview {
    type State = PreviewState;

    fn draw(
        &self,
        state: &PreviewState,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: Cursor,
    ) -> Vec<Geometry> {
        let stale = state
            .painted
            .borrow()
            .as_ref()
            .is_none_or(|(areas, at)| areas[..] != self.geometry[..] || *at != bounds);
        if stale {
            state.cache.clear();
            *state.painted.borrow_mut() = Some((self.geometry.to_vec(), bounds));
        }
        vec![state.cache.draw(renderer, bounds.size(), |frame| {
            frame.fill_rectangle(
                Point::ORIGIN,
                bounds.size(),
                Color::from(self.palette.bg_deep),
            );

            for area in self.geometry.iter() {
                let mut point =
                    Point::new(area.bounds.x * bounds.width, area.bounds.y * bounds.height);
                let mut size = Size::new(
                    area.bounds.width * bounds.width,
                    area.bounds.height * bounds.height,
                );
                let color = match area.kind {
                    AreaKind::Split => self.palette.line_soft.into(),
                    AreaKind::Module => {
                        point.x += self.metrics.module_inset;
                        point.y += self.metrics.module_inset;
                        size.width = (size.width - self.metrics.module_inset * 2.0).max(0.0);
                        size.height = (size.height - self.metrics.module_inset * 2.0).max(0.0);
                        frame.fill_rectangle(point, size, Color::from(self.palette.bg_panel));
                        self.palette.line.into()
                    }
                };
                frame.stroke_rectangle(
                    point,
                    size,
                    Stroke::default()
                        .with_color(color)
                        .with_width(self.metrics.line_width),
                );
            }
        })]
    }
}

#[derive(derive_more::Deref, derive_more::From)]
struct PreviewGeometry(Vec<PreviewArea>);

impl PreviewGeometry {
    fn new(layout: &LayoutGeometry) -> Self {
        Self(
            layout
                .normalized()
                .map(|(kind, bounds)| PreviewArea {
                    kind,
                    bounds: UnitRect {
                        x: bounds.x,
                        y: bounds.y,
                        width: bounds.w,
                        height: bounds.h,
                    },
                })
                .collect(),
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
struct PreviewArea {
    kind: AreaKind,
    bounds: UnitRect,
}

#[derive(Clone, Copy, PartialEq)]
struct UnitRect {
    height: f32,
    width: f32,
    x: f32,
    y: f32,
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{draw::Rect, render::geometry::PlacedArea};

    fn area(kind: AreaKind, x: f32, y: f32, w: f32, h: f32) -> PlacedArea {
        PlacedArea {
            kind,
            bounds: Rect { x, y, w, h },
        }
    }

    /// The preview draws the solved bounds scaled to the unit rectangle of the
    /// source viewport, so a boundary the document layout moved off its weight
    /// share stays moved in the preview.
    #[kithara::test]
    fn solved_bounds_are_projected_into_the_unit_square() {
        let geometry = LayoutGeometry::new(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 500.0,
                h: 100.0,
            },
            vec![
                area(AreaKind::Split, 0.0, 0.0, 500.0, 100.0),
                area(AreaKind::Module, 0.0, 0.0, 100.0, 100.0),
                area(AreaKind::Module, 100.0, 0.0, 400.0, 100.0),
            ],
        );

        assert_eq!(
            geometry.normalized().collect::<Vec<_>>(),
            [
                (
                    AreaKind::Split,
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 1.0,
                        h: 1.0
                    }
                ),
                (
                    AreaKind::Module,
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 0.2,
                        h: 1.0
                    }
                ),
                (
                    AreaKind::Module,
                    Rect {
                        x: 0.2,
                        y: 0.0,
                        w: 0.8,
                        h: 1.0
                    }
                ),
            ],
            "the moved boundary is the boundary the preview shows"
        );
    }

    /// The preview takes the source origin out of the placed rectangles before
    /// it scales them, so a layout solved at an origin is projected the same.
    #[kithara::test]
    fn the_source_origin_is_taken_out_of_the_placed_rectangles() {
        let geometry = LayoutGeometry::new(
            Rect {
                x: 40.0,
                y: 20.0,
                w: 200.0,
                h: 100.0,
            },
            vec![area(AreaKind::Module, 40.0, 20.0, 200.0, 100.0)],
        );

        assert_eq!(
            geometry.normalized().collect::<Vec<_>>(),
            [(
                AreaKind::Module,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 1.0
                }
            )],
            "a rectangle at the source origin fills the unit square"
        );
    }

    /// A viewport with no width or no height has no unit square to project
    /// into: it projects no areas at all rather than dividing by zero into
    /// coordinates nothing can draw.
    #[kithara::test]
    fn a_degenerate_viewport_projects_no_areas() {
        for viewport in [
            Rect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 100.0,
            },
            Rect {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 0.0,
            },
        ] {
            let geometry = LayoutGeometry::new(
                viewport,
                vec![area(AreaKind::Module, 0.0, 0.0, 100.0, 100.0)],
            );

            assert!(
                geometry.normalized().next().is_none(),
                "a viewport with neither width nor height must project no areas"
            );
        }
    }

    /// Only the branches the source layout placed are drawn: the areas are the
    /// ones the solved layout answers with, never the ones it skipped.
    #[kithara::test]
    fn only_the_placed_areas_are_drawn() {
        let geometry = LayoutGeometry::new(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 300.0,
                h: 100.0,
            },
            vec![area(AreaKind::Module, 0.0, 0.0, 300.0, 100.0)],
        );

        let preview = PreviewGeometry::new(&geometry);

        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].kind, AreaKind::Module);
    }
}
