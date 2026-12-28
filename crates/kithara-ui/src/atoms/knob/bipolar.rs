use num_traits::cast::AsPrimitive;

use super::dial::{Dial, Face, Turn};
use crate::{
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    render::Skin,
    shaping::TextContext,
    skin::{BipolarKnobSkin, TextRoleSkin},
};

/// The position an owner reports, or nothing for a value no dial can show.
pub(crate) fn reported(position: f64) -> Option<f32> {
    (-1.0..=1.0).contains(&position).then(|| position.as_())
}

#[derive(Clone, PartialEq)]
pub(crate) struct BipolarKnobData {
    /// The names of the left side, the centre and the right side.
    pub(crate) codes: Option<[String; 3]>,
    pub(crate) label: Option<String>,
    pub(crate) position: Option<f32>,
    pub(crate) disabled: bool,
    pub(crate) dot: bool,
}

impl BipolarKnobData {
    fn code(&self) -> Option<&str> {
        let [left, centre, right] = self.codes.as_ref()?;
        Some(match self.position? {
            position if position < 0.0 => left,
            position if position > 0.0 => right,
            _ => centre,
        })
    }
}

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(data = BipolarKnobData, draw = self.paint(list, text, data, bounds))]
pub(crate) struct BipolarKnob {
    dial: Dial,
    metrics: BipolarKnobSkin,
    amount: Rgba,
    code: Rgba,
    dot: Rgba,
    off: Rgba,
    tick: Rgba,
    tick_off: Rgba,
}

impl BipolarKnob {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = skin.bipolar_knob;
        Self {
            amount: skin.rgba(metrics.amount_text.color),
            code: skin.rgba(metrics.code_text.color),
            dial: Dial::new(skin),
            dot: skin.rgba(metrics.dot_color),
            metrics,
            off: skin.rgba(metrics.off_color),
            tick: skin.rgba(metrics.tick_color),
            tick_off: skin.rgba(metrics.tick_off_color),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &BipolarKnobData,
        bounds: Rect,
    ) {
        let (face, row) = self.dial.rects(data.label.is_some(), bounds);
        if face.radius > 0.0 {
            self.paint_dial(list, text, data, face);
        }
        if let Some(label) = data.label.as_deref() {
            self.paint_caption(list, text, (data, label), row);
        }
    }

    fn paint_caption(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        (data, label): (&BipolarKnobData, &str),
        row: Rect,
    ) {
        let side = self.metrics.dot_size;
        let lead = if data.dot {
            side + self.metrics.dot_gap
        } else {
            0.0
        };
        let (at, height) = self
            .dial
            .caption((list, text), label, (row, lead), data.disabled);
        if data.dot {
            let turned = data.position.is_some_and(|position| position != 0.0);
            let color = if turned {
                self.dial.value_color
            } else {
                self.dot
            };
            list.fill_rect(
                Rect {
                    h: side,
                    w: side,
                    x: at.x,
                    y: at.y + (height - side) / 2.0,
                },
                self.dial.shown(color, data.disabled),
            );
        }
    }

    fn paint_dial(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &BipolarKnobData,
        face: Face,
    ) {
        const MIDDLE: f32 = 0.5;

        let metrics = self.metrics;
        let shown = |color| self.dial.shown(color, data.disabled);
        let side = (face.radius + self.dial.metrics.outer_inset) * 2.0;
        let code = data.code().filter(|_| side >= metrics.coded_side);
        let body = self.dial.body_radius(face);
        let start = if code.is_some() {
            metrics.coded_indicator_start
        } else {
            self.dial.metrics.small_indicator_start
        };
        let turn = data.position.map(|position| Turn {
            from: MIDDLE,
            to: (position + 1.0) / 2.0,
            span: (body * start, body - self.dial.metrics.small_indicator_inset),
        });
        self.dial.paint(list, face, turn.as_ref(), data.disabled);

        let off = data.position == Some(0.0);
        let Face { center, radius } = face;
        let tick = |reach: f32| Pt {
            x: center.x,
            y: center.y - radius + reach,
        };
        let reach = metrics.tick_length / 2.0;
        list.stroke_line(
            tick(-reach),
            tick(reach),
            shown(if off { self.tick_off } else { self.tick }),
            metrics.tick_width,
        );

        let (Some(code), Some(position)) = (code, data.position) else {
            return;
        };
        let mut word = |word: &str, role: TextRoleSkin, color: Rgba, y: f32| {
            let run = text.shape(word, role, None);
            list.text(
                &run,
                word,
                Transform::translate(Pt {
                    x: center.x - run.width() / 2.0,
                    y: y - run.height() / 2.0,
                }),
                shown(if off { self.off } else { color }),
            );
        };
        word(code, metrics.code_text, self.code, center.y);
        let amount = if off {
            "\u{2014}".to_owned()
        } else {
            self.percent(position)
        };
        word(
            &amount,
            metrics.amount_text,
            self.amount,
            center.y + radius - metrics.amount_lift,
        );
    }

    /// What the side sends: nothing up to the floor, then a straight line to
    /// all of it.
    fn percent(&self, position: f32) -> String {
        const PERCENT: f32 = 100.0;

        let floor = self.metrics.floor;
        let amount = ((position.abs() - floor) / (1.0 - floor)).max(0.0);
        (amount * PERCENT).round().to_string()
    }

    /// What the dial says in words: the side and what it sends.
    #[cfg(feature = "masonry")]
    pub(crate) fn words(&self, data: &BipolarKnobData) -> Option<String> {
        let code = data.code()?;
        let position = data.position?;
        Some(if position == 0.0 {
            code.to_owned()
        } else {
            format!("{code} {}%", self.percent(position))
        })
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, DrawList, Geom, Paint},
        skin::ColorRole,
    };

    fn data(position: f64) -> BipolarKnobData {
        BipolarKnobData {
            codes: Some(["SND", "OFF", "INS"].map(str::to_owned)),
            disabled: false,
            dot: false,
            label: None,
            position: reported(position),
        }
    }

    fn painted(data: &BipolarKnobData, side: f32) -> DrawList {
        let mut list = DrawListBuilder::default();
        let bounds = Rect {
            h: if data.label.is_some() {
                side + 11.0
            } else {
                side
            },
            w: side,
            x: 0.0,
            y: 0.0,
        };
        BipolarKnob::new(builtin::skin()).paint(
            &mut list,
            &mut TextContext::new().unwrap(),
            data,
            bounds,
        );
        list.finish()
    }

    fn words(list: &DrawList) -> Vec<(&str, Rgba)> {
        list.commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Text { content, color, .. } => Some((content.as_ref(), *color)),
                _ => None,
            })
            .collect()
    }

    fn round(value: f32) -> f32 {
        (value * 100.0).round() / 100.0
    }

    fn arcs(list: &DrawList) -> Vec<(f32, f32)> {
        list.commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Stroke {
                    geom: Geom::Arc { start, end, .. },
                    ..
                } => Some((round(start.to_degrees()), round(end.to_degrees()))),
                _ => None,
            })
            .collect()
    }

    /// The lines of a dial with their distance from its centre: the pointer,
    /// then the tick.
    fn lines(list: &DrawList, side: f32) -> Vec<(f32, f32, Rgba)> {
        let center = Pt {
            x: side / 2.0,
            y: side / 2.0,
        };
        list.commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Stroke {
                    geom: Geom::Line { from, to },
                    color,
                    ..
                } => Some((
                    round(center.distance(*from)),
                    round(center.distance(*to)),
                    *color,
                )),
                _ => None,
            })
            .collect()
    }

    #[kithara::test]
    #[case::left(-0.45, "SND", "39", 209.25)]
    #[case::right(0.7, "INS", "67", 364.5)]
    #[case::left_end(-1.0, "SND", "100", 135.0)]
    #[case::right_end(1.0, "INS", "100", 405.0)]
    #[case::below_the_floor(0.05, "INS", "0", 276.75)]
    #[case::at_the_floor(-0.1, "SND", "0", 256.5)]
    fn a_turned_dial_names_its_side_and_its_amount(
        #[case] position: f64,
        #[case] code: &str,
        #[case] amount: &str,
        #[case] angle: f32,
    ) {
        let palette = &builtin::skin().palette;
        let list = painted(&data(position), 42.0);

        assert_eq!(
            words(&list),
            [
                (code, palette[ColorRole::Text]),
                (amount, palette[ColorRole::TextDim])
            ]
        );
        assert_eq!(arcs(&list), [(135.0, 405.0), (270.0, angle)]);
        assert_eq!(
            lines(&list, 42.0),
            [
                (9.3, 11.24, palette[ColorRole::Text]),
                (20.5, 15.5, palette[ColorRole::TextDim])
            ]
        );
    }

    #[kithara::test]
    fn the_centre_is_off_and_sends_a_dash() {
        let palette = &builtin::skin().palette;
        let list = painted(&data(0.0), 42.0);

        assert_eq!(
            words(&list),
            [
                ("OFF", palette[ColorRole::Muted]),
                ("\u{2014}", palette[ColorRole::Muted])
            ]
        );
        assert_eq!(arcs(&list)[1], (270.0, 270.0));
        assert_eq!(lines(&list, 42.0)[1].2, palette[ColorRole::Text]);
    }

    #[kithara::test]
    fn a_compact_dial_and_a_dial_without_codes_keep_the_arc_alone() {
        let bare = BipolarKnobData {
            codes: None,
            ..data(0.5)
        };
        for (data, side, body) in [
            (data(0.5), 37.0, 10.54),
            (bare.clone(), 42.0, 12.24),
            (bare, 28.0, 7.48),
        ] {
            let list = painted(&data, side);

            assert_eq!(words(&list), []);
            assert_eq!(arcs(&list), [(135.0, 405.0), (270.0, 337.5)]);
            let (inner, outer, _) = lines(&list, side)[0];
            assert!((inner - body * 0.35).abs() < 0.01, "{inner}");
            assert!((outer - (body - 1.0)).abs() < 0.01, "{outer}");
        }
        assert_eq!(words(&painted(&data(0.5), 38.0)).len(), 2);
    }

    #[kithara::test]
    #[case(0.0, ColorRole::Line)]
    #[case(0.05, ColorRole::Accent)]
    fn the_dot_lights_when_the_dial_leaves_the_centre(
        #[case] position: f64,
        #[case] color: ColorRole,
    ) {
        let list = painted(
            &BipolarKnobData {
                dot: true,
                label: Some("FLTR".to_owned()),
                ..data(position)
            },
            42.0,
        );
        let Some(DrawCmd::Fill {
            geom: Geom::Rect(dot),
            paint: Paint::Solid(paint),
        }) = list.commands().last()
        else {
            panic!("the dot follows its caption");
        };

        assert_eq!(*paint, builtin::skin().palette[color]);
        assert_eq!((dot.w, dot.h), (4.0, 4.0));
        assert!(dot.y > 42.0 && dot.x > 0.0, "{dot:?}");
        assert_eq!(words(&list).last().map(|word| word.0), Some("FLTR"));
    }

    #[kithara::test]
    #[case(f64::NAN)]
    #[case(-1.001)]
    #[case(1.5)]
    fn a_position_outside_the_travel_is_not_shown(#[case] position: f64) {
        let list = painted(&data(position), 42.0);

        assert_eq!(words(&list), []);
        assert_eq!(arcs(&list), [(135.0, 405.0)]);
        assert_eq!(lines(&list, 42.0).len(), 1, "the tick alone");
    }
}
