use crate::{
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    module::{KnobOrigin, KnobStyle},
    render::Skin,
    shaping::TextContext,
    skin::KnobSkin,
};

#[derive(Clone, PartialEq)]
pub(crate) struct KnobData {
    pub(crate) label: Option<String>,
    pub(crate) disabled: bool,
    pub(crate) value: f32,
}

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(data = KnobData, draw = self.paint(list, text, data, bounds))]
pub(crate) struct Knob {
    origin: KnobOrigin,
    style: KnobStyle,
    metrics: KnobSkin,
    body_border: Rgba,
    body_fill: Rgba,
    indicator: Rgba,
    label: Rgba,
    track: Rgba,
    value_color: Rgba,
}

impl Knob {
    pub(crate) fn new(style: KnobStyle, origin: KnobOrigin, skin: &Skin) -> Self {
        let metrics = skin.knob;
        Self {
            origin,
            style,
            body_border: skin.rgba(metrics.body_border),
            body_fill: skin.rgba(metrics.body_fill),
            indicator: skin.rgba(metrics.indicator_color),
            label: skin.rgba(metrics.label_text.color),
            metrics,
            track: skin.rgba(metrics.track_color),
            value_color: skin.rgba(metrics.value_color),
        }
    }

    /// Where the pointer begins and ends, measured from the centre.
    fn indicator_span(&self, body_radius: f32) -> (f32, f32) {
        match self.style {
            KnobStyle::Small => (
                body_radius * self.metrics.small_indicator_start,
                body_radius - self.metrics.small_indicator_inset,
            ),
            KnobStyle::Default | KnobStyle::Medium | KnobStyle::Large => (0.0, body_radius),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &KnobData,
        bounds: Rect,
    ) {
        let metrics = self.metrics;
        let shown = |color: Rgba| Rgba {
            a: if data.disabled {
                color.a * metrics.disabled_alpha
            } else {
                color.a
            },
            ..color
        };
        let (dial, caption) = self.rects(bounds);
        let side = dial.w.min(dial.h);
        let radius = side / 2.0;
        let center = Pt {
            x: dial.x + dial.w / 2.0,
            y: dial.y + dial.h / 2.0,
        };
        let angle = metrics.start_angle + metrics.sweep_angle * data.value;
        let origin = match self.origin {
            KnobOrigin::Center => metrics.neutral_angle,
            KnobOrigin::Start => metrics.start_angle,
        };

        if radius > 0.0 {
            list.stroke_arc(
                center,
                radius,
                metrics.start_angle,
                metrics.start_angle + metrics.sweep_angle,
                shown(Rgba {
                    a: metrics.track_alpha,
                    ..self.track
                }),
                metrics.track_width,
            );
            list.stroke_arc(
                center,
                radius,
                origin,
                angle,
                shown(self.value_color),
                metrics.track_width,
            );

            let body_radius = metrics.body_ratio * radius;
            list.fill_circle(center, body_radius, shown(self.body_fill));
            list.stroke_circle(
                center,
                body_radius,
                shown(self.body_border),
                metrics.body_border_width,
            );
            let (inner, outer) = self.indicator_span(body_radius);
            let along = |radius: f32| Pt {
                x: center.x + angle.cos() * radius,
                y: center.y + angle.sin() * radius,
            };
            list.stroke_line(
                along(inner),
                along(outer),
                shown(self.indicator),
                metrics.indicator_width,
            );
        }

        if let Some(label) = data.label.as_deref() {
            let role = metrics.label_text;
            let run = text.shape(label, role, None);
            list.text(
                &run,
                label,
                Transform::translate(Pt {
                    x: caption.x + (caption.w - run.width()) / 2.0,
                    y: caption.y,
                }),
                shown(self.label),
            );
        }
    }

    /// The dial and the row its caption takes. The small face takes no caption,
    /// so it has no such row.
    fn rects(&self, bounds: Rect) -> (Rect, Rect) {
        const DIAMETER_SCALE: f32 = 2.0;

        let metrics = self.metrics;
        let (label_height, label_gap) = match self.style {
            KnobStyle::Small => (0.0, 0.0),
            KnobStyle::Default | KnobStyle::Medium | KnobStyle::Large => {
                (metrics.label_height, metrics.label_gap)
            }
        };
        let caption_height = label_height.min(bounds.h);
        let available = (bounds.h - caption_height).max(0.0);
        let gap = label_gap.min(available);
        let dial_height = available - gap;
        let inset = metrics
            .outer_inset
            .min(bounds.w / DIAMETER_SCALE)
            .min(dial_height / DIAMETER_SCALE);
        (
            Rect {
                h: dial_height - inset * DIAMETER_SCALE,
                w: bounds.w - inset * DIAMETER_SCALE,
                x: bounds.x + inset,
                y: bounds.y + inset,
            },
            Rect {
                h: caption_height,
                w: bounds.w,
                x: bounds.x,
                y: bounds.y + dial_height + gap,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::{DrawCmd, DrawList, Geom, Paint},
        ids::SourceUri,
    };

    mod consts {
        use super::Rect;

        /// The box of the small face without a caption.
        pub(super) const FACE: Rect = Rect {
            h: 26.0,
            w: 26.0,
            x: 0.0,
            y: 0.0,
        };
    }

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
        let knob = face(KnobStyle::Default, KnobOrigin::Center, &skin);
        let (dial, caption) = knob.rects(bounds);

        assert_eq!(
            dial.h + metrics.outer_inset * 2.0 + metrics.label_gap + caption.h,
            bounds.h
        );
        assert_eq!(caption.h, metrics.label_height);
        assert!(caption.y >= dial.y + dial.h);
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

    fn record(label: Option<&str>, skin: &Skin) -> DrawList {
        const BOUNDS: Rect = Rect {
            h: 39.0,
            w: 28.0,
            x: 0.0,
            y: 0.0,
        };

        painted(
            &face(KnobStyle::Default, KnobOrigin::Center, skin),
            &KnobData {
                disabled: false,
                label: label.map(str::to_owned),
                value: 0.25,
            },
            BOUNDS,
        )
    }

    fn face(style: KnobStyle, origin: KnobOrigin, skin: &Skin) -> Knob {
        Knob::new(style, origin, skin)
    }

    fn painted(knob: &Knob, data: &KnobData, bounds: Rect) -> DrawList {
        let mut list = DrawListBuilder::default();
        knob.paint(&mut list, &mut TextContext::new().unwrap(), data, bounds);
        list.finish()
    }

    /// The parts of a dial in drawing order, each with its colour.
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
        let [
            DrawCmd::Stroke {
                geom:
                    Geom::Arc {
                        center,
                        radius,
                        start,
                        end,
                    },
                color: track,
                pen: track_pen,
            },
            DrawCmd::Stroke {
                geom:
                    Geom::Arc {
                        start: from,
                        end: to,
                        ..
                    },
                color: value,
                ..
            },
            DrawCmd::Fill {
                geom: Geom::Circle { radius: body, .. },
                paint: Paint::Solid(body_color),
            },
            DrawCmd::Stroke {
                geom: Geom::Circle { radius: rim, .. },
                color: rim_color,
                pen: rim_pen,
            },
            DrawCmd::Stroke {
                geom:
                    Geom::Line {
                        from: inner,
                        to: outer,
                    },
                color: pointer,
                pen: pointer_pen,
            },
            ..,
        ] = list.commands()
        else {
            panic!("a dial draws two arcs, a body, a rim and a pointer");
        };
        Dial {
            track: (
                round(*radius),
                degrees(*start),
                degrees(*end),
                track_pen.width,
                *track,
            ),
            value: (degrees(*from), degrees(*to), *value),
            body: (round(*body), *body_color),
            rim: (round(*rim), rim_pen.width, *rim_color),
            pointer: (
                round(center.distance(*inner)),
                round(center.distance(*outer)),
                pointer_pen.width,
                *pointer,
            ),
        }
    }

    fn at(value: f32) -> KnobData {
        KnobData {
            value,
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
            let drawn = dial(&painted(
                &face(KnobStyle::Small, origin, skin),
                &at(value),
                consts::FACE,
            ));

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
            let bounds = Rect {
                h: side + 11.0,
                w: side,
                x: 0.0,
                y: 0.0,
            };
            let drawn = dial(&painted(
                &face(style, KnobOrigin::Center, skin),
                &at(0.5),
                bounds,
            ));
            let radius = side / 2.0 - 3.0;

            assert_eq!(drawn.track.0, radius);
            assert_eq!((drawn.pointer.0, drawn.pointer.1), (0.0, drawn.body.0));
        }
    }

    #[kithara::test]
    fn an_inert_dial_draws_the_same_shapes_at_the_skin_opacity() {
        let skin = builtin::skin();
        let knob = face(KnobStyle::Small, KnobOrigin::Start, skin);
        let inert = KnobData {
            disabled: true,
            ..at(0.5)
        };
        let (live, faded) = (
            dial(&painted(&knob, &at(0.5), consts::FACE)),
            dial(&painted(&knob, &inert, consts::FACE)),
        );
        let fade = |color: Rgba| Rgba {
            a: color.a * 0.3,
            ..color
        };

        assert_eq!(faded.track.4, fade(live.track.4));
        assert_eq!(
            faded.value,
            (live.value.0, live.value.1, fade(live.value.2))
        );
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
