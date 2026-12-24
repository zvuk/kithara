use crate::{
    draw::{DrawListBuilder, Rect, Rgba},
    shaping::GlyphRun,
    skin::FrameSkin,
};

pub(crate) fn quad(
    list: &mut DrawListBuilder,
    bounds: Rect,
    frame: FrameSkin,
    fill: Rgba,
    stroke: Rgba,
) {
    list.fill_rounded_rect(bounds, frame.radius, fill);
    border(list, bounds, frame, stroke);
}

/// A frame drawn inside `bounds` rather than astride its edge, so a bordered
/// control occupies exactly the box it was given.
pub(crate) fn border(list: &mut DrawListBuilder, bounds: Rect, frame: FrameSkin, color: Rgba) {
    if frame.border_width <= 0.0 {
        return;
    }
    let inset = frame.border_width / 2.0;
    list.stroke_rounded_rect(
        Rect {
            h: (bounds.h - frame.border_width).max(0.0),
            w: (bounds.w - frame.border_width).max(0.0),
            x: bounds.x + inset,
            y: bounds.y + inset,
        },
        frame.radius,
        color,
        frame.border_width,
    );
}

/// The whole pixel a coordinate belongs to, ties going the same way on both
/// sides of the origin.
pub(crate) fn snap(value: f32) -> f32 {
    (value + 0.5).floor()
}

/// A rule down `bounds`, drawn on the pixel columns it covers.
///
/// A stroked line centers on its coordinate, splitting a 1 px rule across two
/// columns. Area-sampling backends draw two dim columns while snapping backends
/// draw one crisp line. Filling the covered columns matches pixels on both.
pub(crate) fn rule(list: &mut DrawListBuilder, bounds: Rect, x: f32, width: f32, color: Rgba) {
    let left = snap(x - width / 2.0);
    list.fill_rect(
        Rect {
            h: bounds.h,
            w: (snap(x + width / 2.0) - left).max(1.0),
            x: left,
            y: bounds.y,
        },
        color,
    );
}

pub(crate) fn center_y(bounds: Rect, run: &GlyphRun) -> f32 {
    bounds.y + (bounds.h - run.height()) / 2.0
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{Rect, border, quad, rule};
    use crate::{
        draw::{DrawCmd, DrawListBuilder, Geom, Pen, Rgba},
        skin::{ColorRole, FrameSkin},
    };

    mod consts {
        use super::{Rect, Rgba};

        pub(super) const BOX: Rect = Rect {
            h: 20.0,
            w: 40.0,
            x: 4.0,
            y: 6.0,
        };

        pub(super) const COLUMN: Rect = Rect {
            h: 60.0,
            w: 300.0,
            x: 0.0,
            y: 12.0,
        };

        pub(super) const INK: Rgba = Rgba {
            a: 1.0,
            b: 1.0,
            g: 1.0,
            r: 1.0,
        };
    }

    const fn framed(border_width: f32) -> FrameSkin {
        FrameSkin {
            border_width,
            border: ColorRole::Line,
            radius: 0.0,
        }
    }

    const fn rounded(border_width: f32, radius: f32) -> FrameSkin {
        FrameSkin {
            border_width,
            radius,
            border: ColorRole::Line,
        }
    }

    fn framed_commands(border_width: f32, radius: f32, color: Rgba) -> Vec<DrawCmd> {
        let mut list = DrawListBuilder::default();
        border(&mut list, consts::BOX, rounded(border_width, radius), color);
        list.finish().commands().to_vec()
    }

    #[kithara::test]
    fn a_border_sits_inside_the_box_it_frames() {
        let mut list = DrawListBuilder::default();
        border(&mut list, consts::BOX, framed(2.0), consts::INK);

        assert!(matches!(
            list.finish().commands(),
            [DrawCmd::Stroke {
                geom: Geom::Rect(Rect {
                    h: 18.0,
                    w: 38.0,
                    x: 5.0,
                    y: 7.0,
                }),
                pen: Pen { width: 2.0, .. },
                ..
            }]
        ));
    }

    #[kithara::test]
    fn a_border_of_no_width_draws_nothing() {
        assert!(framed_commands(0.0, 0.0, consts::INK).is_empty());
    }

    #[kithara::test]
    fn a_border_of_negative_width_draws_nothing() {
        assert!(framed_commands(-2.0, 0.0, consts::INK).is_empty());
    }

    #[kithara::test]
    fn a_border_wider_than_its_box_clamps_the_inner_edges() {
        let commands = framed_commands(64.0, 0.0, consts::INK);

        assert!(matches!(
            commands.as_slice(),
            [DrawCmd::Stroke {
                geom: Geom::Rect(Rect {
                    h: 0.0,
                    w: 0.0,
                    x: 36.0,
                    y: 38.0,
                }),
                pen: Pen { width: 64.0, .. },
                ..
            }]
        ));
    }

    #[kithara::test]
    fn a_border_keeps_the_radius_the_skin_gives_it() {
        let commands = framed_commands(2.0, 6.0, consts::INK);

        assert!(matches!(
            commands.as_slice(),
            [DrawCmd::Stroke {
                geom: Geom::RoundedRect {
                    rect: Rect {
                        h: 18.0,
                        w: 38.0,
                        x: 5.0,
                        y: 7.0,
                    },
                    radius: 6.0,
                },
                ..
            }]
        ));
    }

    #[kithara::test]
    fn a_border_is_drawn_in_the_colour_the_caller_names() {
        let asked = Rgba {
            a: 0.5,
            b: 0.25,
            g: 0.75,
            r: 0.125,
        };
        let commands = framed_commands(2.0, 0.0, asked);

        assert!(matches!(
            commands.as_slice(),
            [DrawCmd::Stroke { color, .. }] if *color == asked
        ));
    }

    #[kithara::test]
    fn a_quad_without_a_border_draws_only_its_fill() {
        let mut list = DrawListBuilder::default();
        quad(
            &mut list,
            consts::BOX,
            framed(0.0),
            consts::INK,
            consts::INK,
        );

        assert!(matches!(list.finish().commands(), [DrawCmd::Fill { .. }]));
    }

    fn ruled(x: f32, width: f32) -> Rect {
        let mut list = DrawListBuilder::default();
        rule(&mut list, consts::COLUMN, x, width, consts::INK);
        let commands = list.finish().commands().to_vec();
        match commands.as_slice() {
            [
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    ..
                },
            ] => *rect,
            other => panic!("a rule must fill one rectangle: {other:?}"),
        }
    }

    #[kithara::test]
    fn a_rule_between_two_columns_covers_the_one_it_falls_in() {
        let drawn = ruled(10.3, 1.0);

        assert_eq!((drawn.x, drawn.w), (10.0, 1.0));
    }

    #[kithara::test]
    fn a_rule_on_a_column_edge_covers_one_column_too() {
        let drawn = ruled(10.0, 1.0);

        assert_eq!((drawn.x, drawn.w), (10.0, 1.0));
    }

    #[kithara::test]
    fn a_rule_keeps_the_width_the_skin_gives_it() {
        assert_eq!(ruled(10.0, 2.0).w, 2.0);
    }

    #[kithara::test]
    fn a_rule_runs_the_height_of_the_box_it_marks() {
        let drawn = ruled(10.3, 1.0);

        assert_eq!((drawn.y, drawn.h), (consts::COLUMN.y, consts::COLUMN.h));
    }
}
