use num_traits::cast::AsPrimitive;

use super::RouteData;
use crate::{
    atoms::knob::{Dial, Face, centred},
    draw::{DrawListBuilder, Pt, Rect, Rgba},
    render::Skin,
    shaping::TextContext,
    skin::DualRingKnobSkin,
};

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(data = RouteData, draw = self.paint(list, text, data, bounds))]
pub(crate) struct DualRingKnob {
    dial: Dial,
    metrics: DualRingKnobSkin,
    /// Whether the modes stand as marks above the dial.
    geometry: Disc,
    amount: Rgba,
    code: Rgba,
    disc: Rgba,
    disc_border: Rgba,
    idle: Rgba,
    idle_border: Rgba,
    idle_fill: Rgba,
    mark: Rgba,
    mark_on: Rgba,
    ring: Rgba,
}

/// The same dial bounds and disc radius drive paint and hit tests.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Disc {
    inset: f32,
    ratio: f32,
    head: f32,
}

impl Disc {
    pub(crate) fn new(skin: &Skin, steps: bool) -> Self {
        let metrics = skin.dual_ring_knob;
        Self {
            inset: skin.knob.outer_inset,
            ratio: metrics.inner_disc_ratio,
            head: if steps {
                metrics.mark_size + metrics.pip_lift
            } else {
                0.0
            },
        }
    }

    pub(crate) fn bounds(self, bounds: Rect) -> Rect {
        let head = self.head.min(bounds.h);
        Rect {
            h: bounds.h - head,
            y: bounds.y + head,
            ..bounds
        }
    }

    pub(crate) fn holds(self, point: Pt, bounds: Rect) -> bool {
        let Face { center, radius } = Face::inside(bounds, self.inset);
        center.distance(point) <= radius * self.ratio
    }
}

impl DualRingKnob {
    pub(crate) fn new(steps: bool, skin: &Skin) -> Self {
        let metrics = skin.dual_ring_knob;
        Self {
            amount: skin.rgba(metrics.amount_text.color),
            code: skin.rgba(metrics.code_text.color),
            dial: Dial::new(skin),
            disc: skin.rgba(metrics.disc_fill),
            disc_border: skin.rgba(metrics.disc_border),
            idle: skin.rgba(metrics.idle_color),
            idle_border: skin.rgba(metrics.idle_border),
            idle_fill: skin.rgba(metrics.idle_fill),
            mark: skin.rgba(metrics.mark_color),
            mark_on: skin.rgba(metrics.mark_on_color),
            metrics,
            ring: skin.rgba(skin.knob.track_color),
            geometry: Disc::new(skin, steps),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &RouteData,
        bounds: Rect,
    ) {
        if self.geometry.head > 0.0 {
            self.paint_marks(list, data, bounds);
        }
        let dial = self.geometry.bounds(bounds);
        let face = Face::inside(dial, self.geometry.inset);
        if face.radius > 0.0 {
            self.paint_dial(list, text, data, face);
        }
    }

    fn paint_dial(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &RouteData,
        Face { center, radius }: Face,
    ) {
        let metrics = self.metrics;
        let idle = data.idle();
        let shown = |color| self.dial.shown(color, data.disabled);
        let state = |live, still| shown(if idle { still } else { live });
        let start = self.dial.metrics.start_angle;
        let mut arc = |share: f32, color| {
            let end = start + self.dial.metrics.sweep_angle * share;
            list.stroke_arc(center, radius, start, end, shown(color), metrics.ring_width);
        };
        arc(1.0, self.ring);
        if let Some(amount) = data.amount.filter(|amount| !idle && *amount > 0.0) {
            arc(amount, self.dial.value_color);
        }

        let disc = radius * self.geometry.ratio;
        list.fill_circle(center, disc, state(self.disc, self.idle_fill));
        list.stroke_circle(
            center,
            disc,
            state(self.disc_border, self.idle_border),
            self.dial.metrics.body_border_width,
        );
        if let Some(code) = data.code() {
            let color = state(self.code, self.idle);
            centred((list, text), (code, metrics.code_text), color, center);
        }
        if let Some(amount) = data.percent() {
            let color = state(self.amount, self.idle);
            let at = Pt {
                y: center.y + radius - metrics.amount_lift,
                ..center
            };
            centred((list, text), (&amount, metrics.amount_text), color, at);
        }
    }

    fn paint_marks(&self, list: &mut DrawListBuilder, data: &RouteData, bounds: Rect) {
        let side = self.metrics.mark_size;
        let pitch = side + self.metrics.pip_gap;
        let count: f32 = data.items.len().as_();
        let left = bounds.x + (bounds.w - (count * pitch - self.metrics.pip_gap)) / 2.0;
        for index in 0..data.items.len() {
            let color = if data.mode == Some(index) {
                self.mark_on
            } else {
                self.mark
            };
            list.fill_rect(
                Rect {
                    h: side,
                    w: side,
                    x: left + pitch * AsPrimitive::<f32>::as_(index),
                    y: bounds.y,
                },
                self.dial.shown(color, data.disabled),
            );
        }
    }
}
