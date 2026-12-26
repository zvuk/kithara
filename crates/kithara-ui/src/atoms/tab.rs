use std::f32::consts::FRAC_PI_2;

use crate::{
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    hosts::solve::{Length, Size},
    module::TabSide,
    render::Skin,
    shaping::{GlyphRun, TextContext},
    skin::{TabLargeSkin, TextRoleSkin},
};

#[derive(Clone, PartialEq)]
pub(crate) struct TabLarge {
    active_color: Rgba,
    divider: Rgba,
    idle_color: Rgba,
    underline: Rgba,
    side: TabSide,
    metrics: TabLargeSkin,
    role: TextRoleSkin,
}

impl TabLarge {
    pub(crate) fn new(side: TabSide, skin: &Skin) -> Self {
        let metrics = skin.tab_large;
        let (role, idle) = match side {
            TabSide::Top => (metrics.text, metrics.idle_text_color),
            TabSide::Left => (metrics.rail.text, metrics.rail.idle_text_color),
        };
        Self {
            metrics,
            role,
            side,
            active_color: skin.rgba(role.color),
            divider: skin.rgba(metrics.rail.divider_color),
            idle_color: skin.rgba(idle),
            underline: skin.rgba(metrics.underline_color),
        }
    }

    /// The box a tab asks for, said once for both hosts.
    ///
    /// A tab is as wide as its word. Tab strips are heading rows, not equal
    /// columns, so filling equal shares would shift neighbors on word changes.
    /// A tab in a rail is as wide as the rail, and the tabs of one column share
    /// its height.
    pub(crate) const fn declared_length(&self) -> Size<Length> {
        match self.side {
            TabSide::Top => Size::new(Length::Shrink, Length::Fixed(self.metrics.height)),
            TabSide::Left => Size::new(Length::Fixed(self.metrics.rail.width), Length::Fill),
        }
    }

    pub(crate) fn intrinsic_size(&self, text: &mut TextContext, label: &str) -> (f32, f32) {
        match self.side {
            TabSide::Top => {
                let run = self.shape(text, label);
                (run.width() + self.metrics.pad_x * 2.0, self.metrics.height)
            }
            TabSide::Left => (self.metrics.rail.width, 0.0),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        label: &str,
        active: bool,
        bounds: Rect,
    ) {
        match self.side {
            TabSide::Top => self.paint_across(list, text, label, active, bounds),
            TabSide::Left => self.paint_upright(list, text, label, active, bounds),
        }
    }

    /// The label stands on its end and reads from bottom to top, centred in
    /// what the mark and the divider leave.
    fn paint_upright(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        label: &str,
        active: bool,
        bounds: Rect,
    ) {
        let (mark, divider) = (
            self.metrics.underline_width,
            self.metrics.rail.divider_width,
        );
        let run = self.shape(text, label);
        let color = if active {
            self.active_color
        } else {
            self.idle_color
        };
        list.text(
            &run,
            label,
            Transform::translate(Pt {
                x: -run.width() / 2.0,
                y: -run.height() / 2.0,
            })
            .then(Transform::rotate(-FRAC_PI_2))
            .then(Transform::translate(Pt {
                x: bounds.x + (bounds.w - mark) / 2.0,
                y: bounds.y + (bounds.h - divider) / 2.0,
            })),
            color,
        );
        list.fill_rect(
            Rect {
                h: divider,
                w: bounds.w,
                x: bounds.x,
                y: bounds.y + bounds.h - divider,
            },
            self.divider,
        );
        if active {
            list.fill_rect(
                Rect {
                    h: bounds.h,
                    w: mark,
                    x: bounds.x + bounds.w - mark,
                    y: bounds.y,
                },
                self.underline,
            );
        }
    }

    fn paint_across(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        label: &str,
        active: bool,
        bounds: Rect,
    ) {
        let run = self.shape(text, label);
        let label_height =
            (bounds.h - self.metrics.pad_y * 2.0 - self.metrics.underline_width).max(0.0);
        list.text(
            &run,
            label,
            Transform::translate(Pt {
                x: bounds.x + self.metrics.pad_x,
                y: bounds.y + self.metrics.pad_y + (label_height - run.height()) / 2.0,
            }),
            if active {
                self.active_color
            } else {
                self.idle_color
            },
        );
        if active {
            list.fill_rect(
                Rect {
                    h: self.metrics.underline_width,
                    w: (bounds.w - self.metrics.pad_x * 2.0).max(0.0),
                    x: bounds.x + self.metrics.pad_x,
                    y: bounds.y + bounds.h - self.metrics.pad_y - self.metrics.underline_width,
                },
                self.underline,
            );
        }
    }

    fn shape(&self, text: &mut TextContext, label: &str) -> GlyphRun {
        text.shape(label, self.role, None)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, Geom, Paint},
    };

    #[kithara::test]
    fn shaped_width_stays_equal_to_the_iced_tab_width() {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let (width, height) =
            TabLarge::new(TabSide::Top, skin).intrinsic_size(&mut text, "DECK MICRO");

        assert!(
            (width - 94.0).abs() < 0.001,
            "iced measured this label and skin at 94 px; a {width} px shaped width would resize \
             the tab when its module becomes hosted"
        );
        assert_eq!(height, 28.0);
    }

    #[kithara::test]
    fn only_an_active_tab_draws_the_underline() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: skin.tab_large.height,
            w: 94.0,
            x: 3.0,
            y: 5.0,
        };
        let tab = TabLarge::new(TabSide::Top, skin);
        let draw = |active| {
            let mut text = TextContext::from(skin.text_resources.as_ref());
            let mut builder = DrawListBuilder::default();
            tab.paint(&mut builder, &mut text, "DECK MICRO", active, bounds);
            builder.finish()
        };
        let active = draw(true);
        let inactive = draw(false);

        let [label, underline] = active.commands() else {
            panic!("an active tab must draw its label followed by its underline");
        };
        assert!(matches!(
            label,
            DrawCmd::Text { content, color, .. }
                if content == "DECK MICRO" && *color == skin.palette.text
        ));
        assert!(matches!(
            underline,
            DrawCmd::Fill {
                geom: Geom::Rect(Rect {
                    h: 2.0,
                    w: 66.0,
                    x: 17.0,
                    y: 31.0,
                }),
                paint: Paint::Solid(color),
            } if *color == skin.palette.accent
        ));
        assert!(matches!(
            inactive.commands(),
            [DrawCmd::Text { content, color, .. }]
                if content == "DECK MICRO" && *color == skin.palette.text_dim
        ));
    }

    #[kithara::test]
    fn a_rail_tab_reads_upwards_and_marks_the_side_of_its_body() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 41.0,
            w: 20.0,
            x: 3.0,
            y: 5.0,
        };
        let tab = TabLarge::new(TabSide::Left, skin);
        let draw = |active| {
            let mut text = TextContext::from(skin.text_resources.as_ref());
            let mut builder = DrawListBuilder::default();
            tab.paint(&mut builder, &mut text, "MASTER", active, bounds);
            builder.finish()
        };
        let rect = |command: &DrawCmd| match command {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint: Paint::Solid(color),
            } => (*rect, *color),
            other => panic!("a rail tab must fill a rect here, not {other:?}"),
        };

        let open = draw(true);
        let [
            DrawCmd::Text {
                run,
                transform,
                color,
                ..
            },
            divider,
            mark,
        ] = open.commands()
        else {
            panic!("an open rail tab draws its label, its divider and its mark");
        };
        let at = |x: f32, y: f32| {
            let point = transform.apply(Pt { x, y });
            ((point.x * 100.0).round(), (point.y * 100.0).round())
        };
        assert_eq!(*color, skin.palette.text);
        assert_eq!(tab.role.size, 7.0);
        assert_eq!(
            at(run.width() / 2.0, run.height() / 2.0),
            (1200.0, 2500.0),
            "the label stands in the middle of what the mark and the divider leave"
        );
        assert!(
            at(0.0, 0.0).1 > at(run.width(), 0.0).1 && at(0.0, 0.0).0 == at(run.width(), 0.0).0,
            "the label must run straight up"
        );
        assert_eq!(
            rect(divider),
            (
                Rect {
                    h: 1.0,
                    w: 20.0,
                    x: 3.0,
                    y: 45.0,
                },
                skin.palette.line_inner,
            )
        );
        assert_eq!(
            rect(mark),
            (
                Rect {
                    h: 41.0,
                    w: 2.0,
                    x: 21.0,
                    y: 5.0,
                },
                skin.palette.accent,
            )
        );

        assert!(matches!(
            draw(false).commands(),
            [DrawCmd::Text { color, .. }, DrawCmd::Fill { .. }] if *color == skin.palette.muted
        ));
    }
}
