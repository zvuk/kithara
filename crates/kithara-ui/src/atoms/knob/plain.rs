use super::dial::{Dial, Face, Turn};
use crate::{
    draw::{DrawListBuilder, Rect},
    module::{KnobOrigin, KnobStyle},
    render::Skin,
    shaping::TextContext,
};

#[derive(Clone, PartialEq)]
pub(crate) struct KnobData {
    pub(crate) label: Option<String>,
    pub(crate) disabled: bool,
    pub(crate) value: Option<f32>,
}

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(data = KnobData, draw = self.paint(list, text, data, bounds))]
pub(crate) struct Knob {
    origin: KnobOrigin,
    style: KnobStyle,
    dial: Dial,
}

impl Knob {
    pub(crate) fn new(style: KnobStyle, origin: KnobOrigin, skin: &Skin) -> Self {
        Self {
            origin,
            style,
            dial: Dial::new(skin),
        }
    }

    fn indicator_span(&self, body_radius: f32) -> (f32, f32) {
        let metrics = self.dial.metrics;
        match self.style {
            KnobStyle::Small => (
                body_radius * metrics.small_indicator_start,
                body_radius - metrics.small_indicator_inset,
            ),
            KnobStyle::Default | KnobStyle::Medium | KnobStyle::Large => (0.0, body_radius),
        }
    }

    /// Where the value arc starts, as a share of the travel. A neutral outside
    /// the travel takes its nearest end.
    fn origin_share(&self) -> f32 {
        let metrics = self.dial.metrics;
        match self.origin {
            KnobOrigin::Center => ((metrics.neutral_angle - metrics.start_angle)
                / metrics.sweep_angle)
                .clamp(0.0, 1.0),
            KnobOrigin::Start => 0.0,
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &KnobData,
        bounds: Rect,
    ) {
        let Some(value) = data.value else {
            return;
        };
        let (face, caption) = self.rects(bounds);
        if face.radius > 0.0 {
            let turn = Turn {
                from: self.origin_share(),
                to: value,
                span: self.indicator_span(self.dial.body_radius(face)),
            };
            self.dial.paint(list, face, Some(&turn), data.disabled);
        }
        if let Some(label) = data.label.as_deref() {
            self.dial
                .caption((list, text), label, (caption, 0.0), data.disabled);
        }
    }

    /// Small knobs have no caption row.
    fn rects(&self, bounds: Rect) -> (Face, Rect) {
        self.dial
            .rects(!matches!(self.style, KnobStyle::Small), bounds)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, DrawList, Geom, Paint, Rgba},
        ids::SourceUri,
        skin::parse_skin_over,
    };

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        FillCircle,
        StrokeCircle,
        StrokeArc,
        StrokeLine,
        Text,
        Other,
    }

    #[kithara::test]
    fn knob_emits_ordered_commands_with_optional_text() {
        let origin = SourceUri("knob.kskin.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();
        let labelled = record(Some("GAIN"), &skin);
        let unlabelled = record(None, &skin);

        assert_eq!(
            kinds(&labelled),
            [
                Kind::StrokeArc,
                Kind::StrokeArc,
                Kind::FillCircle,
                Kind::StrokeCircle,
                Kind::StrokeLine,
                Kind::Text,
            ]
        );
        assert_eq!(
            kinds(&unlabelled),
            [
                Kind::StrokeArc,
                Kind::StrokeArc,
                Kind::FillCircle,
                Kind::StrokeCircle,
                Kind::StrokeLine,
            ]
        );
        assert_eq!(
            &labelled.commands()[..labelled.commands().len() - 1],
            unlabelled.commands(),
            "the dial recording must not depend on caption presence"
        );
        assert!(matches!(
            labelled.commands().last(),
            Some(DrawCmd::Text { content, .. }) if content == "GAIN"
        ));
    }

    #[kithara::test]
    fn caption_row_and_outer_inset_are_carved_from_the_bounds() {
        let origin = SourceUri("knob.kskin.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();
        let bounds = Rect {
            h: 39.0,
            w: 28.0,
            x: 0.0,
            y: 0.0,
        };
        let metrics = skin.knob;
        let knob = Knob::new(KnobStyle::Default, KnobOrigin::Center, &skin);
        let (dial, caption) = knob.rects(bounds);

        assert_eq!(
            (dial.radius + metrics.outer_inset) * 2.0 + metrics.label_gap + caption.h,
            bounds.h
        );
        assert_eq!(caption.h, metrics.label_height);
        assert!(caption.y >= dial.center.y + dial.radius);
    }

    #[kithara::test]
    fn six_character_eq_captions_fit_single_line_within_28px_skin_knob() {
        let origin = SourceUri("knob.kskin.ron".to_owned());
        let skin = Skin::resolve(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
        )
        .unwrap();

        for caption in ["HI-MID", "LO-MID"] {
            let recorded = record(Some(caption), &skin);
            let Some(DrawCmd::Text { run, .. }) = recorded.commands().last() else {
                panic!("expected text command for {caption}");
            };
            let baselines: Vec<f32> = run
                .segments()
                .iter()
                .flat_map(|segment| segment.glyphs().iter().map(|glyph| glyph.y))
                .collect();
            let first = baselines[0];
            assert!(
                baselines.iter().all(|y| (*y - first).abs() < 1e-4),
                "{caption} wrapped onto multiple baselines: {baselines:?}"
            );
            assert!(
                run.width() <= 28.0,
                "{caption} width {} exceeds 28.0px knob box",
                run.width()
            );
        }
    }

    #[kithara::test]
    #[case::small(KnobStyle::Small)]
    #[case::large(KnobStyle::Large)]
    fn a_centered_knob_starts_its_arc_inside_the_travel(#[case] style: KnobStyle) {
        const WIDTH: f32 = 28.0;
        const HEIGHT: f32 = 39.0;
        const MIDDLE: f32 = 0.5;
        let origin = SourceUri("knob.kskin.ron".to_owned());
        for line in [
            "start_angle: 10000000.0, sweep_angle: 3.4",
            "start_angle: 0.0, sweep_angle: 1.2e-38",
        ] {
            let patch =
                format!(r#"(schema: "kithara.skin", version: 1, id: "wide", knob: ({line}))"#);
            let doc = parse_skin_over(builtin::skin_doc(), &patch, &origin).unwrap();
            let skin =
                Skin::resolve(doc, builtin::text_doc(), &origin, &builtin::resolver()).unwrap();
            let low = skin.knob.start_angle;
            let high = low + skin.knob.sweep_angle;
            let knob = Knob::new(style, KnobOrigin::Center, &skin);
            for value in [0.0, MIDDLE, 1.0] {
                for (start, end) in arcs(&painted(&knob, &at(value), WIDTH, HEIGHT)) {
                    assert!(
                        start.is_finite() && end.is_finite(),
                        "{line} {style:?} {value}: {start} {end}"
                    );
                    assert!(
                        start >= low && start <= high,
                        "{line} {style:?} {value}: {start}"
                    );
                    assert!(end >= low && end <= high, "{line} {style:?} {value}: {end}");
                }
            }
        }
    }

    fn arcs(list: &DrawList) -> Vec<(f32, f32)> {
        list.commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Stroke {
                    geom: Geom::Arc { start, end, .. },
                    ..
                } => Some((*start, *end)),
                _ => None,
            })
            .collect()
    }

    fn record(label: Option<&str>, skin: &Skin) -> DrawList {
        let knob = Knob::new(KnobStyle::Default, KnobOrigin::Center, skin);
        let mut data = at(0.25);
        data.label = label.map(str::to_owned);
        painted(&knob, &data, 28.0, 39.0)
    }

    fn painted(knob: &Knob, data: &KnobData, w: f32, h: f32) -> DrawList {
        let (x, y) = (0.0, 0.0);
        let bounds = Rect { x, y, w, h };
        let mut list = DrawListBuilder::default();
        knob.paint(&mut list, &mut TextContext::new().unwrap(), data, bounds);
        list.finish()
    }

    struct Dial {
        track: (f32, f32, f32, f32, Rgba),
        value: (f32, f32, Rgba),
        body: (f32, Rgba),
        rim: (f32, f32, Rgba),
        pointer: (f32, f32, f32, Rgba),
    }

    fn dial(list: &DrawList) -> Dial {
        const DEGREES: f32 = 100.0;

        let round = |value: f32| (value * 1000.0).round() / 1000.0;
        let degrees = |angle: f32| (angle.to_degrees() * DEGREES).round() / DEGREES;
        let commands = list.commands();
        let stroke = |index: usize| match &commands[index] {
            DrawCmd::Stroke { geom, color, pen } => (geom, *color, pen.width),
            other => panic!("expected stroke at {index}, got {other:?}"),
        };
        let arc = |i| match stroke(i) {
            (
                Geom::Arc {
                    center,
                    radius,
                    start,
                    end,
                },
                color,
                width,
            ) => (
                *center,
                (round(*radius), degrees(*start), degrees(*end), width, color),
            ),
            _ => panic!("expected arc at {i}"),
        };
        let (center, track) = arc(0);
        let (_, (_, start, end, _, value)) = arc(1);
        let DrawCmd::Fill {
            geom: Geom::Circle { radius: body, .. },
            paint: Paint::Solid(fill),
        } = &commands[2]
        else {
            panic!("solid body")
        };
        let (Geom::Circle { radius: rim, .. }, border, edge) = stroke(3) else {
            panic!("rim")
        };
        let (Geom::Line { from, to }, pointer, weight) = stroke(4) else {
            panic!("pointer")
        };
        let distance = |p| round(center.distance(p));
        Dial {
            track,
            value: (start, end, value),
            body: (round(*body), *fill),
            rim: (round(*rim), edge, border),
            pointer: (distance(*from), distance(*to), weight, pointer),
        }
    }

    fn at(value: f32) -> KnobData {
        KnobData {
            value: Some(value),
            disabled: false,
            label: None,
        }
    }

    #[kithara::test]
    #[case(0.0, 135.0)]
    #[case(0.5, 270.0)]
    #[case(1.0, 405.0)]
    fn the_small_face_draws_the_reference_dial(#[case] value: f32, #[case] angle: f32) {
        let skin = builtin::skin();
        let palette = &skin.palette;
        for (origin, from) in [(KnobOrigin::Start, 135.0), (KnobOrigin::Center, 270.0)] {
            let knob = Knob::new(KnobStyle::Small, origin, skin);
            let drawn = dial(&painted(&knob, &at(value), 26.0, 26.0));
            assert_eq!(drawn.track, (10.0, 135.0, 405.0, 2.0, palette.line));
            assert_eq!(drawn.value, (from, angle, palette.accent));
            assert_eq!(drawn.body, (6.8, palette.bg_select));
            assert_eq!(drawn.rim, (6.8, 1.0, palette.line));
            assert_eq!(drawn.pointer, (2.38, 5.8, 2.0, palette.text));
        }
    }

    #[kithara::test]
    fn the_other_faces_keep_their_dial_and_their_caption_row() {
        let skin = builtin::skin();
        for (style, side) in [
            (KnobStyle::Default, 28.0),
            (KnobStyle::Medium, 34.0),
            (KnobStyle::Large, 38.0),
        ] {
            let knob = Knob::new(style, KnobOrigin::Center, skin);
            let drawn = dial(&painted(&knob, &at(0.5), side, side + 11.0));
            let radius = side / 2.0 - 3.0;

            assert_eq!(drawn.track.0, radius);
            assert_eq!((drawn.pointer.0, drawn.pointer.1), (0.0, drawn.body.0));
        }
    }

    #[kithara::test]
    fn an_inert_dial_draws_the_same_shapes_at_the_skin_opacity() {
        let skin = builtin::skin();
        let knob = Knob::new(KnobStyle::Small, KnobOrigin::Start, skin);
        let mut data = at(0.5);
        let live = dial(&painted(&knob, &data, 26.0, 26.0));
        data.disabled = true;
        let faded = dial(&painted(&knob, &data, 26.0, 26.0));
        let fade = |mut color: Rgba| {
            color.a *= 0.3;
            color
        };
        let (from, to, value) = live.value;
        assert_eq!(faded.track.4, fade(live.track.4));
        assert_eq!(faded.value, (from, to, fade(value)));
        assert_eq!(faded.body, (live.body.0, fade(live.body.1)));
        assert_eq!(faded.rim.2, fade(live.rim.2));
        assert_eq!(faded.pointer.3, fade(live.pointer.3));
    }

    fn kinds(list: &DrawList) -> Vec<Kind> {
        let commands = list.commands();
        commands
            .iter()
            .map(|command| match command {
                DrawCmd::Fill {
                    geom: Geom::Circle { .. },
                    ..
                } => Kind::FillCircle,
                DrawCmd::Stroke {
                    geom: Geom::Circle { .. },
                    ..
                } => Kind::StrokeCircle,
                DrawCmd::Stroke {
                    geom: Geom::Arc { .. },
                    ..
                } => Kind::StrokeArc,
                DrawCmd::Stroke {
                    geom: Geom::Line { .. },
                    ..
                } => Kind::StrokeLine,
                DrawCmd::Text { .. } => Kind::Text,
                _ => Kind::Other,
            })
            .collect()
    }
}
