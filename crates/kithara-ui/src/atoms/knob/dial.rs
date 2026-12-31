use crate::{
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    render::Skin,
    shaping::TextContext,
    skin::{KnobSkin, TextRoleSkin},
};

/// The parts that every dial has: the arc, the body, the pointer and the
/// caption.
#[derive(Clone, PartialEq)]
pub(crate) struct Dial {
    pub(crate) metrics: KnobSkin,
    body_border: Rgba,
    body_fill: Rgba,
    indicator: Rgba,
    label: Rgba,
    track: Rgba,
    pub(crate) value_color: Rgba,
}

/// Where a dial stands in its box.
#[derive(Clone, Copy)]
pub(crate) struct Face {
    pub(crate) center: Pt,
    pub(crate) radius: f32,
}

impl Face {
    /// The largest dial in the middle of a box, with this inset from its edge.
    pub(crate) fn inside(bounds: Rect, inset: f32) -> Self {
        Self {
            center: Pt {
                x: bounds.x + bounds.w / 2.0,
                y: bounds.y + bounds.h / 2.0,
            },
            radius: (bounds.w.min(bounds.h) / 2.0 - inset).max(0.0),
        }
    }
}

/// Draws a word with its middle at this point.
pub(crate) fn centred(
    (list, text): (&mut DrawListBuilder, &mut TextContext),
    (word, role): (&str, TextRoleSkin),
    color: Rgba,
    at: Pt,
) {
    let run = text.shape(word, role, None);
    list.text(
        &run,
        word,
        Transform::translate(Pt {
            x: at.x - run.width() / 2.0,
            y: at.y - run.height() / 2.0,
        }),
        color,
    );
}

/// A colour of a control that is inert or not, which the skin fades.
pub(crate) fn faded(color: Rgba, alpha: f32, disabled: bool) -> Rgba {
    Rgba {
        a: if disabled { color.a * alpha } else { color.a },
        ..color
    }
}

/// What a dial points at, as shares of its travel, and the span of its pointer
/// from the centre.
pub(crate) struct Turn {
    pub(crate) from: f32,
    pub(crate) to: f32,
    pub(crate) span: (f32, f32),
}

impl Dial {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = skin.knob;
        Self {
            body_border: skin.rgba(metrics.body_border),
            body_fill: skin.rgba(metrics.body_fill),
            indicator: skin.rgba(metrics.indicator_color),
            label: skin.rgba(metrics.label_text.color),
            metrics,
            track: skin.rgba(metrics.track_color),
            value_color: skin.rgba(metrics.value_color),
        }
    }

    pub(crate) fn body_radius(&self, face: Face) -> f32 {
        self.metrics.body_ratio * face.radius
    }

    /// Draws the caption after a lead of this width, both in the middle of the
    /// row. Answers the point where the lead begins and the height of the text.
    pub(crate) fn caption(
        &self,
        (list, text): (&mut DrawListBuilder, &mut TextContext),
        label: &str,
        (row, lead): (Rect, f32),
        disabled: bool,
    ) -> (Pt, f32) {
        let run = text.shape(label, self.metrics.label_text, None);
        let at = Pt {
            x: row.x + (row.w - lead - run.width()) / 2.0,
            y: row.y,
        };
        list.text(
            &run,
            label,
            Transform::translate(Pt {
                x: at.x + lead,
                ..at
            }),
            self.shown(self.label, disabled),
        );
        (at, run.height())
    }

    /// Draws the arc, the body and the pointer. A dial without a turn has
    /// nothing to point at.
    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        Face { center, radius }: Face,
        turn: Option<&Turn>,
        disabled: bool,
    ) {
        let metrics = self.metrics;
        let angle = |share: f32| metrics.start_angle + metrics.sweep_angle * share;
        list.stroke_arc(
            center,
            radius,
            angle(0.0),
            angle(1.0),
            self.shown(
                Rgba {
                    a: metrics.track_alpha,
                    ..self.track
                },
                disabled,
            ),
            metrics.track_width,
        );
        if let Some(turn) = turn {
            list.stroke_arc(
                center,
                radius,
                angle(turn.from),
                angle(turn.to),
                self.shown(self.value_color, disabled),
                metrics.track_width,
            );
        }

        let body_radius = metrics.body_ratio * radius;
        list.fill_circle(center, body_radius, self.shown(self.body_fill, disabled));
        list.stroke_circle(
            center,
            body_radius,
            self.shown(self.body_border, disabled),
            metrics.body_border_width,
        );
        if let Some(turn) = turn {
            let along = |radius: f32| Pt {
                x: center.x + angle(turn.to).cos() * radius,
                y: center.y + angle(turn.to).sin() * radius,
            };
            list.stroke_line(
                along(turn.span.0),
                along(turn.span.1),
                self.shown(self.indicator, disabled),
                metrics.indicator_width,
            );
        }
    }

    /// The dial and the row its caption takes. A dial without a caption has no
    /// such row.
    pub(crate) fn rects(&self, captioned: bool, bounds: Rect) -> (Face, Rect) {
        let metrics = self.metrics;
        let (label_height, label_gap) = if captioned {
            (metrics.label_height, metrics.label_gap)
        } else {
            (0.0, 0.0)
        };
        let caption_height = label_height.min(bounds.h);
        let available = (bounds.h - caption_height).max(0.0);
        let gap = label_gap.min(available);
        let dial_height = available - gap;
        (
            Face::inside(
                Rect {
                    h: dial_height,
                    ..bounds
                },
                metrics.outer_inset,
            ),
            Rect {
                h: caption_height,
                w: bounds.w,
                x: bounds.x,
                y: bounds.y + dial_height + gap,
            },
        )
    }

    /// Applies the skin opacity to disabled dials.
    pub(crate) fn shown(&self, color: Rgba, disabled: bool) -> Rgba {
        faded(color, self.metrics.disabled_alpha, disabled)
    }
}
