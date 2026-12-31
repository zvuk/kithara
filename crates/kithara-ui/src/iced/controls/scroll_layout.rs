use iced::{
    Point, Rectangle, Size,
    advanced::{
        layout::{Layout, Node},
        mouse::Cursor,
    },
};

use crate::{draw::Pt, hosts::scroll::Window};

pub(in crate::iced) fn place(window: &mut Window, nodes: &mut [Node], size: Size) {
    match nodes {
        [child] => {
            let at = window.placement(
                Pt {
                    x: child.size().width,
                    y: child.size().height,
                },
                Pt {
                    x: size.width,
                    y: size.height,
                },
            );
            child.move_to_mut(Point::new(at.x, at.y));
        }
        [leading, header, rows] => {
            let at = window.section(
                [
                    leading.size().height,
                    header.size().height,
                    rows.size().height,
                ],
                size.height,
            );
            leading.move_to_mut(Point::new(0.0, at.leading));
            header.move_to_mut(Point::new(0.0, at.header));
            rows.move_to_mut(Point::new(0.0, at.rows));
        }
        _ => unreachable!("one child and an optional section"),
    }
}

pub(in crate::iced) fn pointer_regions(
    layout: Layout<'_>,
    cursor: Cursor,
    rail: f32,
) -> impl Iterator<Item = (Layout<'_>, Cursor)> {
    let bounds = layout.bounds();
    let shown = Rectangle {
        x: bounds.x + rail,
        width: (bounds.width - rail * 2.0).max(0.0),
        ..bounds
    };
    let cursor = clipped(cursor, shown);
    regions(layout).map(move |(child, region)| (child, clipped(cursor, region)))
}

pub(in crate::iced) fn regions(
    layout: Layout<'_>,
) -> impl Iterator<Item = (Layout<'_>, Rectangle)> {
    let bounds = layout.bounds();
    let header = layout.children().nth(1).map(|child| child.bounds());
    layout.children().enumerate().map(move |(index, child)| {
        let region = match (index, header) {
            (0, Some(head)) => Rectangle {
                height: (head.y - bounds.y).clamp(0.0, bounds.height),
                ..bounds
            },
            (1, Some(head)) => head.intersection(&bounds).unwrap_or_default(),
            (2, Some(head)) => {
                let y = head.y + head.height;
                Rectangle {
                    y,
                    height: (bounds.y + bounds.height - y).max(0.0),
                    ..bounds
                }
            }
            _ => bounds,
        };
        (child, region)
    })
}

/// The pointer as the children of one box see it: itself while it is inside
/// that box, and nothing at all while it is outside. A child laid out past
/// the edge of a viewport is not under a pointer that never entered it.
/// That holds whatever the child's own layout still says its box is.
pub(in crate::iced) fn clipped(cursor: Cursor, bounds: Rectangle) -> Cursor {
    match cursor.position() {
        Some(point) if bounds.contains(point) => cursor,
        Some(_) | None => Cursor::Unavailable,
    }
}
