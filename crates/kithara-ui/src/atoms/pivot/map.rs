use crate::{
    draw::{DrawListBuilder, FillRule, Pt, Rect, Rgba, Transform, Verb},
    render::{PortalMapView, PortalTarget, Skin},
    shaping::TextContext,
    skin::{PortalMapSkin, TextRoleSkin},
};

/// A tempo axis with one arc from the master tempo to each target.
#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(
    data = PortalMapData,
    draw = self.paint(list, text, data, bounds)
)]
pub(crate) struct PortalMap {
    metrics: PortalMapSkin,
    accent: Rgba,
    background: Rgba,
    line: Rgba,
    line_inner: Rgba,
    muted: Rgba,
    selected: Rgba,
    tick: Rgba,
    role: TextRoleSkin,
}

/// The tempi a portal map draws, owned for as long as the control is mounted.
///
/// The renderer view borrows targets from its build frame. Retained hosts keep
/// the leaf across frames, so the map owns a snapshot instead of a slice.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PortalMapData {
    pub(crate) targets: Vec<PortalTarget>,
    pub(crate) master: f32,
    pub(crate) max: f32,
    pub(crate) min: f32,
}

impl From<PortalMapView<'_>> for PortalMapData {
    fn from(view: PortalMapView<'_>) -> Self {
        Self {
            master: view.master,
            min: view.min,
            max: view.max,
            targets: view.targets.to_vec(),
        }
    }
}

impl PortalMap {
    pub(crate) fn new(skin: &Skin) -> Self {
        let metrics = skin.portal_map;
        Self {
            accent: skin.rgba(metrics.master_color),
            background: skin.rgba(metrics.background_color),
            line: skin.rgba(metrics.axis_color),
            line_inner: skin.rgba(metrics.arc_color),
            metrics,
            muted: skin.rgba(metrics.label.color),
            tick: skin.rgba(metrics.tick_color),
            role: metrics.label,
            selected: skin.rgba(metrics.target_color),
        }
    }

    /// One arc between two tempi, rising proportionally with their distance.
    /// Near portals look like short hops; far ones look tall.
    fn arc(
        &self,
        list: &mut DrawListBuilder,
        master_x: f32,
        target_x: f32,
        axis_y: f32,
        selected: bool,
    ) {
        let radius = (target_x - master_x).abs() / 2.0;
        let center = (master_x + target_x) / 2.0;
        let rise = (radius * self.metrics.arc_height_scale)
            .min((axis_y - self.metrics.arc_top_inset).max(0.0));
        let path = list.path(
            FillRule::NonZero,
            [
                Verb::MoveTo(Pt {
                    x: master_x,
                    y: axis_y,
                }),
                Verb::QuadTo {
                    control: Pt {
                        x: center,
                        y: axis_y - rise,
                    },
                    to: Pt {
                        x: target_x,
                        y: axis_y,
                    },
                },
            ],
        );
        let (color, width) = if selected {
            (self.accent, self.metrics.selected_line_width)
        } else {
            (self.line_inner, self.metrics.line_width)
        };
        list.stroke_path(path, color, width);
    }

    /// The hairline the tempi are measured against, inset from both ends so the
    /// outermost label still has room beside it.
    fn axis(&self, bounds: Rect) -> Rect {
        Rect {
            h: 1.0,
            w: (bounds.w - self.metrics.axis_inset_x * 2.0).max(0.0),
            x: bounds.x + self.metrics.axis_inset_x.min(bounds.w / 2.0),
            y: bounds.y + (bounds.h - self.metrics.axis_offset_bottom).max(0.0),
        }
    }

    fn marker(&self, list: &mut DrawListBuilder, x: f32, axis_y: f32, color: Rgba) {
        let size = self.metrics.marker_size;
        list.fill_rect(
            Rect {
                h: size,
                w: size,
                x: x - size / 2.0,
                y: axis_y - size / 2.0,
            },
            color,
        );
    }

    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        data: &PortalMapData,
        bounds: Rect,
    ) {
        list.fill_rect(bounds, self.background);
        let axis = self.axis(bounds);
        list.fill_rect(axis, self.line);
        let Some(scale) = Scale::new(data.min, data.max, axis) else {
            return;
        };
        self.ticks(list, text, scale, axis.y);
        let master_x = scale.x(data.master);
        for target in &data.targets {
            self.arc(
                list,
                master_x,
                scale.x(target.bpm),
                axis.y,
                target.is_selected,
            );
        }
        self.marker(list, master_x, axis.y, self.accent);
        if let Some(target) = data.targets.iter().find(|target| target.is_selected) {
            self.marker(list, scale.x(target.bpm), axis.y, self.selected);
        }
    }

    fn ticks(&self, list: &mut DrawListBuilder, text: &mut TextContext, scale: Scale, axis_y: f32) {
        const MAX_TICKS: f32 = 512.0;

        let step = self.metrics.tick_step;
        if !step.is_finite() || step <= 0.0 || scale.span / step > MAX_TICKS {
            return;
        }
        let mut bpm = (scale.min / step).ceil() * step;
        let max = scale.min + scale.span;
        while bpm <= max {
            let x = scale.x(bpm).round();
            list.fill_rect(
                Rect {
                    x,
                    h: self.metrics.tick_height,
                    w: 1.0,
                    y: axis_y - self.metrics.tick_height,
                },
                self.tick,
            );
            let label = format!("{bpm:.0}");
            let run = text.shape(&label, self.role, None);
            list.text(
                &run,
                &label,
                Transform::translate(Pt {
                    x: x - self.metrics.label_offset_x,
                    y: axis_y + self.metrics.label_offset_y - run.height() / 2.0,
                }),
                self.muted,
            );
            bpm += step;
        }
    }
}

#[derive(Clone, Copy)]
struct Scale {
    axis: Rect,
    min: f32,
    span: f32,
}

impl Scale {
    fn new(min: f32, max: f32, axis: Rect) -> Option<Self> {
        let span = max - min;
        (min.is_finite() && max.is_finite() && span > 0.0).then_some(Self { axis, min, span })
    }

    fn x(self, bpm: f32) -> f32 {
        let unit = ((bpm - self.min) / self.span).clamp(0.0, 1.0);
        self.axis.x + unit * self.axis.w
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
        skin::parse_skin_over,
    };

    #[kithara::test]
    fn portal_scale_maps_and_clamps_the_declared_tempo_range() {
        let scale = Scale::new(
            88.0,
            180.0,
            Rect {
                h: 1.0,
                w: 276.0,
                x: 12.0,
                y: 0.0,
            },
        )
        .unwrap();

        assert_eq!(scale.x(88.0), 12.0);
        assert_eq!(scale.x(180.0), 288.0);
        assert_eq!(scale.x(60.0), 12.0);
        assert_eq!(scale.x(200.0), 288.0);
    }

    fn drawn(skin: &Skin) -> DrawList {
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let mut list = DrawListBuilder::default();
        let data = PortalMapData {
            master: 120.0,
            min: 60.0,
            max: 180.0,
            targets: vec![PortalTarget {
                bpm: 150.0,
                is_selected: false,
            }],
        };
        PortalMap::new(skin).paint(
            &mut list,
            &mut text,
            &data,
            Rect {
                h: 80.0,
                w: 300.0,
                x: 0.0,
                y: 0.0,
            },
        );
        list.finish()
    }

    /// The square the map puts on the axis for the deck's own tempo: the only
    /// mark drawn the marker's size square.
    fn master_marker(skin: &Skin) -> Rgba {
        let size = skin.portal_map.marker_size;
        drawn(skin)
            .commands()
            .iter()
            .find_map(|command| match command {
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    paint: Paint::Solid(color),
                } if rect.h == size && rect.w == size => Some(*color),
                _ => None,
            })
            .expect("the map must mark the master tempo")
    }

    #[kithara::test]
    fn the_master_marker_takes_the_colour_its_skin_role_names() {
        let skin = builtin::skin();

        assert_eq!(master_marker(skin), skin.rgba(skin.portal_map.master_color));
    }

    #[kithara::test]
    fn the_master_marker_follows_a_skin_written_over_the_builtin_one() {
        let origin = SourceUri("loud.kskin.ron".to_owned());
        let text = r##"(
            schema: "kithara.skin",
            version: 1,
            id: "kithara-loud",
            portal_map: (master_color: Danger),
        )"##;
        let document =
            parse_skin_over(builtin::skin_doc(), text, &origin).expect("the patch parses");
        let skin = Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
            .expect("the patched document resolves");

        assert_eq!(master_marker(&skin), skin.palette.danger);
    }

    /// The arc is the map's core claim. A target at another tempo connects to
    /// the master by a curve, not two unrelated marks.
    #[kithara::test]
    fn a_target_is_drawn_as_a_curve_from_the_master_tempo() {
        let skin = builtin::skin();
        let mut text = TextContext::from(skin.text_resources.as_ref());
        let mut list = DrawListBuilder::default();
        let data = PortalMapData {
            master: 120.0,
            min: 60.0,
            max: 180.0,
            targets: vec![PortalTarget {
                bpm: 150.0,
                is_selected: false,
            }],
        };

        PortalMap::new(skin).paint(
            &mut list,
            &mut text,
            &data,
            Rect {
                h: 80.0,
                w: 300.0,
                x: 0.0,
                y: 0.0,
            },
        );

        let arcs: Vec<_> = list
            .finish()
            .commands()
            .iter()
            .filter_map(|command| match command {
                DrawCmd::Stroke {
                    geom: Geom::Path(path),
                    ..
                } => Some(path.verbs().to_vec()),
                _ => None,
            })
            .collect();
        let [verbs] = arcs.as_slice() else {
            panic!("one target must draw exactly one arc");
        };
        assert!(matches!(
            verbs.as_slice(),
            [Verb::MoveTo(from), Verb::QuadTo { to, .. }] if from.x < to.x
        ));
    }
}
