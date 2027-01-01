use crate::{
    draw::{Pt, Rect},
    hosts::solve,
    module::PopoverAlign,
};

pub(crate) fn place_popover(
    anchor: Rect,
    pointer: Option<Pt>,
    surface: solve::Size,
    viewport: solve::Size,
    align: PopoverAlign,
) -> Pt {
    if let Some(point) = pointer {
        return place_context_menu(point, surface, viewport);
    }
    const FRAME_OVERHANG: f32 = 1.0;

    let from = pointer.map_or(anchor, |point| Rect {
        x: point.x,
        y: point.y,
        w: 0.0,
        h: 0.0,
    });
    let below = from.y + from.h;
    let y = if surface.height <= viewport.height - below {
        below
    } else {
        from.y - surface.height
    };
    let x = match align {
        PopoverAlign::Start => from.x - FRAME_OVERHANG,
        PopoverAlign::End => from.x + from.w + FRAME_OVERHANG - surface.width,
    };
    Pt {
        x: inside(x, surface.width, viewport.width),
        y: inside(y, surface.height, viewport.height),
    }
}

fn inside(start: f32, length: f32, extent: f32) -> f32 {
    start.clamp(0.0, (extent - length).max(0.0))
}

/// Places at the gesture, shifts overflow, and flips when both axes cover it.
#[must_use]
pub(crate) fn place_context_menu(point: Pt, surface: solve::Size, viewport: solve::Size) -> Pt {
    let shift = Pt {
        x: inside(
            point.x - (point.x + surface.width - viewport.width).max(0.0),
            surface.width,
            viewport.width,
        ),
        y: inside(
            point.y - (point.y + surface.height - viewport.height).max(0.0),
            surface.height,
            viewport.height,
        ),
    };
    let under = shift.x < point.x
        && point.x < shift.x + surface.width
        && shift.y < point.y
        && point.y < shift.y + surface.height;
    if !under {
        return shift;
    }
    Pt {
        x: inside(point.x - surface.width, surface.width, viewport.width),
        y: inside(point.y - surface.height, surface.height, viewport.height),
    }
}

/// Where a submenu opens beside its parent, or nothing when neither side has
/// room. The child prefers the right edge, then the left. Vertical overflow
/// shifts the child up so it stays inside `viewport`.
#[must_use]
pub(crate) fn place_beside(
    left: f32,
    right: f32,
    y: f32,
    surface: solve::Size,
    viewport: solve::Size,
) -> Option<Pt> {
    let x = if right + surface.width <= viewport.width {
        right
    } else if left >= surface.width {
        left - surface.width
    } else {
        return None;
    };
    Some(Pt {
        x: inside(x, surface.width, viewport.width),
        y: inside(
            y - (y + surface.height - viewport.height).max(0.0),
            surface.height,
            viewport.height,
        ),
    })
}

/// Clamps a replacement menu so its own size stays inside `viewport`.
#[must_use]
pub(crate) fn clamp_menu(origin: Pt, surface: solve::Size, viewport: solve::Size) -> Pt {
    Pt {
        x: inside(origin.x, surface.width, viewport.width),
        y: inside(origin.y, surface.height, viewport.height),
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn placement_flips_aligns_and_clamps_for_both_hosts() {
        let viewport = solve::Size::new(200.0, 140.0);
        assert_eq!(
            place_popover(
                Rect {
                    x: 40.0,
                    y: 30.0,
                    w: 50.0,
                    h: 20.0,
                },
                None,
                solve::Size::new(100.0, 60.0),
                viewport,
                PopoverAlign::Start,
            ),
            Pt { x: 39.0, y: 50.0 },
        );
        assert_eq!(
            place_popover(
                Rect {
                    x: 180.0,
                    y: 120.0,
                    w: 15.0,
                    h: 15.0,
                },
                None,
                solve::Size::new(100.0, 60.0),
                viewport,
                PopoverAlign::End,
            ),
            Pt { x: 96.0, y: 60.0 },
        );
    }

    mod consts {
        use crate::hosts::solve;
        pub(super) const WINDOW: solve::Size = solve::Size::new(200.0, 140.0);
        pub(super) const MENU: solve::Size = solve::Size::new(100.0, 60.0);
    }

    use consts::{MENU, WINDOW};

    #[kithara::test]
    fn a_menu_with_room_opens_its_top_left_corner_at_the_point() {
        assert_eq!(
            place_context_menu(Pt { x: 20.0, y: 30.0 }, MENU, WINDOW),
            Pt { x: 20.0, y: 30.0 }
        );
    }

    #[kithara::test]
    fn a_menu_crossing_the_right_edge_moves_left_by_the_overflow() {
        assert_eq!(
            place_context_menu(Pt { x: 180.0, y: 30.0 }, MENU, WINDOW),
            Pt { x: 100.0, y: 30.0 }
        );
    }

    #[kithara::test]
    fn a_menu_crossing_the_bottom_edge_moves_up_by_the_overflow() {
        assert_eq!(
            place_context_menu(Pt { x: 20.0, y: 120.0 }, MENU, WINDOW),
            Pt { x: 20.0, y: 80.0 }
        );
    }

    #[kithara::test]
    fn a_menu_that_would_lie_under_the_point_on_both_axes_opens_on_the_other_side() {
        let at = place_context_menu(Pt { x: 180.0, y: 120.0 }, MENU, WINDOW);

        assert_eq!(at, Pt { x: 80.0, y: 60.0 });
        assert!(at.x + MENU.width <= WINDOW.width && at.y + MENU.height <= WINDOW.height);
        assert!(
            !(at.x < 180.0
                && 180.0 < at.x + MENU.width
                && at.y < 120.0
                && 120.0 < at.y + MENU.height)
        );
    }

    #[kithara::test]
    fn a_submenu_opens_beside_the_row_it_hangs_from() {
        assert!(place_beside(0.0, 100.0, 0.0, MENU, WINDOW).is_some());
        assert_eq!(
            place_beside(0.0, 100.0, 40.0, MENU, WINDOW),
            Some(Pt { x: 100.0, y: 40.0 })
        );
        assert_eq!(
            place_beside(150.0, 200.0, 40.0, MENU, WINDOW),
            Some(Pt { x: 50.0, y: 40.0 })
        );
    }

    #[kithara::test]
    fn a_submenu_with_no_room_on_either_side_does_not_fit() {
        assert!(place_beside(40.0, 150.0, 0.0, MENU, WINDOW).is_none());
        assert!(place_beside(0.0, 20.0, 0.0, MENU, WINDOW).is_some());
        assert!(place_beside(0.0, 100.0, 0.0, MENU, solve::Size::new(200.0, 50.0)).is_some());
        assert_eq!(
            clamp_menu(Pt { x: 40.0, y: 100.0 }, MENU, WINDOW),
            Pt { x: 40.0, y: 80.0 }
        );
    }

    #[kithara::test]
    fn a_menu_taller_than_the_window_takes_the_window_height() {
        let tall = solve::Size::new(100.0, WINDOW.height);

        assert_eq!(
            place_context_menu(Pt { x: 20.0, y: 30.0 }, tall, WINDOW),
            Pt { x: 20.0, y: 0.0 }
        );
    }

    #[kithara::test]
    fn a_window_that_shrinks_moves_an_open_menu_and_keeps_it_inside() {
        let point = Pt { x: 120.0, y: 60.0 };
        let shrunk = solve::Size::new(150.0, 100.0);

        assert_eq!(place_context_menu(point, MENU, WINDOW), point);
        let moved = place_context_menu(point, MENU, shrunk);
        assert_eq!(moved, Pt { x: 20.0, y: 0.0 });
        assert!(moved.x >= 0.0 && moved.y >= 0.0);
        assert!(moved.x + MENU.width <= shrunk.width && moved.y + MENU.height <= shrunk.height);
    }
}
