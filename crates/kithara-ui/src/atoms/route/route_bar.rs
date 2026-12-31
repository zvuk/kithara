use super::RouteData;
use crate::{
    atoms::knob::{centred, faded},
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    render::Skin,
    shaping::TextContext,
    skin::{FrameSkin, RouteBarSkin},
};

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(data = RouteData, draw = self.paint(list, text, data, bounds))]
pub(crate) struct RouteBar {
    frame: FrameSkin,
    metrics: RouteBarSkin,
    active: Rgba,
    active_text: Rgba,
    background: Rgba,
    border: Rgba,
    fill: Rgba,
    idle: Rgba,
    mode: Rgba,
    value: Rgba,
    disabled_alpha: f32,
}

/// The widths that the names of the modes take.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BarParts {
    modes: Vec<f32>,
    line: f32,
}

impl BarParts {
    pub(crate) fn new<'a>(
        text: &mut TextContext,
        skin: (&RouteBarSkin, &FrameSkin),
        items: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let (metrics, frame) = skin;
        Self {
            line: frame.border_width,
            modes: items
                .into_iter()
                .map(|item| {
                    let name = text.shape(item, metrics.mode_text, None).width();
                    frame.border_width + metrics.mode_padding * 2.0 + name
                })
                .collect(),
        }
    }

    /// The bar and the button of each mode, side by side inside the frame. A
    /// button begins with the line that parts it from what is before it. The
    /// buttons that do not fit share the width of the frame.
    pub(crate) fn split(&self, bounds: Rect) -> (Rect, Vec<Rect>) {
        let inner = Rect {
            h: (bounds.h - self.line * 2.0).max(0.0),
            w: (bounds.w - self.line * 2.0).max(0.0),
            x: bounds.x + self.line,
            y: bounds.y + self.line,
        };
        let wanted: f32 = self.modes.iter().sum();
        let bar = Rect {
            w: (inner.w - wanted).max(0.0),
            ..inner
        };
        let fit = if wanted > inner.w {
            inner.w / wanted
        } else {
            1.0
        };
        let right = inner.x + inner.w;
        let mut x = bar.x + bar.w;
        let modes = self
            .modes
            .iter()
            .map(|width| {
                let w = if fit < 1.0 {
                    (*width * fit).min(right - x)
                } else {
                    *width
                };
                let mode = Rect { w, x, ..inner };
                x += w;
                mode
            })
            .collect();
        (bar, modes)
    }
}

impl RouteBar {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = skin.route_bar;
        let modes = skin.segmented;
        Self {
            active: skin.rgba(modes.active_background),
            active_text: skin.rgba(modes.active_text),
            background: skin.rgba(modes.background),
            border: skin.rgba(modes.frame.border),
            disabled_alpha: skin.knob.disabled_alpha,
            fill: skin.rgba(metrics.fill_color),
            frame: modes.frame,
            idle: skin.rgba(metrics.idle_color),
            metrics,
            mode: skin.rgba(metrics.mode_text.color),
            value: skin.rgba(metrics.value_text.color),
        }
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &RouteData,
        bounds: Rect,
    ) {
        let shown = |color| faded(color, self.disabled_alpha, data.disabled);
        let items = data.items.iter().map(String::as_str);
        let parts = BarParts::new(text, (&self.metrics, &self.frame), items);
        let (bar, modes) = parts.split(bounds);
        list.fill_rect(bar, shown(self.background));
        self.paint_amount(list, text, data, bar);
        for (index, (mode, name)) in modes.into_iter().zip(&data.items).enumerate() {
            let line = parts.line.min(mode.w);
            list.fill_rect(Rect { w: line, ..mode }, shown(self.border));
            let button = Rect {
                w: mode.w - line,
                x: mode.x + line,
                ..mode
            };
            let active = data.mode == Some(index);
            if active {
                list.fill_rect(button, shown(self.active));
            }
            let color = if active { self.active_text } else { self.mode };
            centred(
                (list, text),
                (name, self.metrics.mode_text),
                shown(color),
                Pt {
                    x: button.x + button.w / 2.0,
                    y: button.y + button.h / 2.0,
                },
            );
        }
        list.stroke_rounded_rect(
            bounds,
            self.frame.radius,
            shown(self.border),
            self.frame.border_width,
        );
    }

    /// Blend each part of the readout with the colour under it.
    fn paint_amount(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &RouteData,
        bar: Rect,
    ) {
        let shown = |color| faded(color, self.disabled_alpha, data.disabled);
        let (Some(amount), Some(word)) = (data.amount, data.percent()) else {
            return;
        };
        let fill = if data.idle() { 0.0 } else { bar.w * amount };
        if fill > 0.0 {
            list.fill_rect(Rect { w: fill, ..bar }, shown(self.fill));
        }
        let run = text.shape(&word, self.metrics.value_text, None);
        let left = bar.w - self.metrics.value_inset - run.width();
        let at = Transform::translate(Pt {
            x: bar.x + left,
            y: bar.y + (bar.h - run.height()) / 2.0,
        });
        if data.idle() {
            list.text(&run, &word, at, shown(self.idle));
            return;
        }
        for (x, w, base) in [
            (bar.x, fill, self.fill),
            (bar.x + fill, bar.w - fill, self.background),
        ] {
            if w > 0.0 && x < bar.x + left + run.width() && x + w > bar.x + left {
                let ink = Rgba {
                    r: (base.r - self.value.r).abs(),
                    g: (base.g - self.value.g).abs(),
                    b: (base.b - self.value.b).abs(),
                    a: self.value.a,
                };
                let mut part = list.child();
                part.text(&run, &word, at, ink);
                list.clip(Rect { x, w, ..bar }, part.finish());
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/route_bar.rs"]
mod tests;
