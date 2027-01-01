use std::{convert::Infallible, sync::LazyLock};

use kithara_platform::time::Duration;
use kithara_ui::{
    builtin,
    draw::{DrawListBuilder, Pt, Rect, Rgba, Transform},
    interact::{Hit, Input, Outcome},
    region::{Axis, Band, Edit, Editor, Error, Region, Source, Wave},
    render::{
        CustomSkin, Skin, UiEvent, WaveBands, WaveBucket, WriteValue,
        custom::{
            CustomKinds, CustomWidget, Half, PairAction, Repaint, Size2, SizeLimits, Surface,
            TextMeasurer, TwoAxis,
        },
    },
    source::UiConfig,
};
use num_traits::cast::AsPrimitive;

/// The kind the gallery document names, and the name this application
/// registers its own widget under.
pub const LADDER: &str = "level-ladder";

/// What the gallery compiles its documents against.
///
/// The registry declares its own names. The compiler rejects unknown kinds
/// against the exact set hosts can mount, avoiding a second list.
#[must_use]
pub fn config() -> &'static UiConfig {
    static CONFIG: LazyLock<UiConfig> = LazyLock::new(|| {
        UiConfig::builder()
            .custom_kinds(kinds().names())
            .context_menus(std::collections::BTreeSet::from(
                ["gallery-item".to_owned()],
            ))
            .build()
    });
    &CONFIG
}

/// The extensions this application offers whichever host draws its document.
#[must_use]
pub fn kinds() -> CustomKinds {
    CustomKinds::default()
        .with(LADDER, || Ladder, |never: Infallible| match never {})
        .with("two-axis", || pair(false), pair_event)
        .with("two-axis-rect", || pair(true), pair_event)
        .with("region-wave", RegionDemo::wave, publish)
        .with("region-envelope", RegionDemo::envelope, publish)
}

/// Content the toolkit does not own: an application-drawn ladder of levels.
///
/// It reads and publishes nothing, enabling a fair host comparison. Only
/// differences in the hosts themselves can change the two pictures.
struct Ladder;

impl Ladder {
    const BARS: f32 = 12.0;
    /// What the tallest bar is drawn in when the skin dresses this kind in
    /// nothing. Every colour here is the widget's own last word, taken only
    /// when the skin says nothing about it.
    const BAR_HIGH: Rgba = Rgba {
        a: 1.0,
        b: 0.85,
        g: 0.55,
        r: 0.20,
    };
    const BAR_LOW: Rgba = Rgba {
        a: 1.0,
        b: 0.30,
        g: 0.55,
        r: 0.20,
    };
    const CAPTION: &'static str = "DRAWN BY THE APPLICATION";
    const GAP: f32 = 6.0;
    const GROUND: Rgba = Rgba {
        a: 1.0,
        b: 0.10,
        g: 0.08,
        r: 0.07,
    };
    const INK: Rgba = Rgba {
        a: 1.0,
        b: 0.72,
        g: 0.70,
        r: 0.68,
    };
    /// The extent this asks for on an axis the document left to it.
    const INTRINSIC: Size2 = Size2::new(240.0, 96.0);
    const PAD: f32 = 12.0;
}

impl CustomWidget for Ladder {
    /// Nothing leaves this widget, and an action type no value inhabits says
    /// so where a unit type would only imply it.
    type Action = Infallible;

    fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
        Self::INTRINSIC
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &CustomSkin,
    ) {
        let role = builtin::skin_doc().text.section;
        let run = text.shape(Self::CAPTION, role, Some(bounds.w));
        list.fill_rounded_rect(bounds, 4.0, skin.color("ground").unwrap_or(Self::GROUND));
        list.text(
            &run,
            Self::CAPTION,
            Transform::translate(Pt {
                x: bounds.x + Self::PAD,
                y: bounds.y + Self::PAD,
            }),
            skin.color("ink").unwrap_or(Self::INK),
        );
        let low = skin.color("bar_low").unwrap_or(Self::BAR_LOW);
        let high = skin.color("bar_high").unwrap_or(Self::BAR_HIGH);
        let top = (bounds.y + Self::PAD * 2.0 + run.height()).round();
        let floor = bounds.y + bounds.h - Self::PAD;
        let room = (floor - top).max(0.0);
        let bars = skin.number("bars").unwrap_or(Self::BARS).max(1.0);
        let span = (bounds.w - Self::PAD * 2.0 - Self::GAP * (bars - 1.0)).max(0.0) / bars;
        for index in 0..bars.whole() {
            let step = AsPrimitive::<f32>::as_(index + 1) / bars;
            let left = (bounds.x + Self::PAD + AsPrimitive::<f32>::as_(index) * (span + Self::GAP))
                .round();
            let right = (left + span).round();
            let ceiling = (floor - room * step).round();
            list.fill_rounded_rect(
                Rect {
                    h: floor - ceiling,
                    w: right - left,
                    x: left,
                    y: ceiling,
                },
                2.0,
                mix(low, high, step),
            );
        }
    }
}

/// Bar colour for this height. The skin names both ladder ends, and
/// intermediate bars interpolate along the line between them.
fn mix(low: Rgba, high: Rgba, step: f32) -> Rgba {
    Rgba {
        a: (high.a - low.a).mul_add(step, low.a),
        b: (high.b - low.b).mul_add(step, low.b),
        g: (high.g - low.g).mul_add(step, low.g),
        r: (high.r - low.r).mul_add(step, low.r),
    }
}

/// How many bars a count written in points asks for.
trait Whole {
    fn whole(self) -> usize;
}

impl Whole for f32 {
    fn whole(self) -> usize {
        AsPrimitive::as_(self)
    }
}

fn pair(rectangle: bool) -> TwoAxis {
    const SIZE: Size2 = Size2::new(140.0, 100.0);
    const HANDLE: Size2 = Size2::new(10.0, 10.0);
    const MARGINS: [f32; 4] = [5.0; 4];
    const POLE: Pt = Pt { x: 70.0, y: 70.0 };
    const INNER: f32 = 20.0;
    const OUTER: f32 = 60.0;
    const CENTER: f32 = 10.0;
    const BAND: u64 = 7;
    const RECTANGLE: u64 = 8;
    const INITIAL: [f32; 2] = [0.5; 2];
    const STEP: f32 = 0.25;

    let Some(control) = Surface::rectangle(SIZE, MARGINS, HANDLE).and_then(|area| {
        if rectangle {
            TwoAxis::new(RECTANGLE, ["X", "Y"], INITIAL, STEP, area)
        } else {
            let arc = area.semicircle(Half::Upper, POLE, INNER, OUTER, Some(CENTER))?;
            TwoAxis::new(BAND, ["Angle", "Radius"], INITIAL, STEP, arc)
        }
    }) else {
        panic!("gallery band must fit its box")
    };
    control
}

fn pair_event(action: PairAction) -> UiEvent {
    let point = |[x, y]: [f32; 2]| WriteValue::Point(Pt { x, y });
    let (target, phase, value) = match action {
        PairAction::Preview(id, pair) => (id, "preview", point(pair)),
        PairAction::Commit(id, pair) => (id, "commit", point(pair)),
        PairAction::Cancel(id, pair) => (id, "cancel", point(pair)),
        PairAction::Activate(id) => (id, "center", WriteValue::Trigger),
        _ => unreachable!("unknown pair action"),
    };
    UiEvent::Write {
        key: format!("gallery.pair.{target}.{phase}"),
        value,
    }
}

#[non_exhaustive]
pub struct RegionDemo {
    editor: Result<Editor, Error>,
    durations: [f64; 2],
    repaint: Repaint,
    skin: &'static Skin,
    buckets: Option<Vec<WaveBucket>>,
}

impl RegionDemo {
    const REGION: Region = Region {
        source: Source {
            key: 9,
            revision: 7,
        },
        extent: [0., 100.],
        trim: [10., 90.],
        fade: [30., 50.],
        step: 1.,
    };

    fn new(skin: &'static Skin, audio: bool) -> Self {
        let editor = Axis::new([20., 60.], 30.).and_then(|axis| Editor::new(Self::REGION, axis));
        let buckets = audio.then(|| {
            (0..=255_u8)
                .map(|i| {
                    let peak = i.wrapping_mul(13).abs_diff(128).saturating_add(64);
                    WaveBucket::from([
                        peak,
                        peak / 2,
                        peak / 3,
                        peak / 4,
                        peak,
                        peak / 3,
                        peak / 2,
                        peak / 4,
                    ])
                })
                .collect()
        });
        Self {
            editor,
            skin,
            buckets,
            repaint: Repaint::None,
            durations: Self::durations(Self::REGION),
        }
    }

    fn durations(region: Region) -> [f64; 2] {
        [
            region.fade[0] - region.trim[0],
            region.trim[1] - region.fade[1],
        ]
    }

    #[must_use]
    pub fn envelope() -> Self {
        Self::new(&builtin::skins()[1], false)
    }

    #[must_use]
    pub fn wave() -> Self {
        Self::new(&builtin::skins()[0], true)
    }
}

impl CustomWidget for RegionDemo {
    type Action = Edit;

    fn frame(&mut self, _: Duration) -> Option<Edit> {
        self.repaint = Repaint::None;
        None
    }

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<Edit> {
        let Ok(editor) = &mut self.editor else {
            return Outcome::IGNORED;
        };
        let focused = editor.focused();
        let outcome = editor.input(input, hit);
        if editor.focused() != focused || outcome.value().is_some() {
            self.repaint = Repaint::NextFrame;
        }
        if let Some(Edit::Commit(change)) = outcome.value() {
            let mut next = editor.accepted();
            match change.handle.band {
                Band::Fade => next.fade = change.pair,
                Band::Trim => {
                    next.trim = change.pair;
                    let [start, end] = next.trim;
                    let [attack, release] = self.durations;
                    let scale = ((end - start) / (attack + release)).min(1.);
                    let left = start + attack * scale;
                    next.fade = [left, (end - release * scale).max(left)];
                }
            }
            let axis = editor.frame(hit.area()).axis;
            if let Err(error) = editor.replace(next, axis) {
                self.editor = Err(error);
                return Outcome::captured().with_ownership(outcome.ownership());
            }
            if change.handle.band == Band::Fade {
                self.durations = Self::durations(next);
            }
        }
        outcome
    }

    fn measure(&mut self, _: &mut TextMeasurer<'_>, _: SizeLimits) -> Size2 {
        Size2::new(200., 80.)
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        text: &mut TextMeasurer<'_>,
        bounds: Rect,
        _: &CustomSkin,
    ) {
        let skin = self.skin;
        let Ok(editor) = &self.editor else {
            list.fill_rect(bounds, skin.palette.danger);
            return;
        };
        if let Err(error) = editor.paint(list, text, bounds, skin, |layer, frame| {
            if let Some(buckets) = &self.buckets {
                return Wave {
                    buckets,
                    source: Self::REGION.source,
                    bands: WaveBands::Three,
                }
                .backdrop(layer, frame, skin);
            }
            layer.fill_rect(bounds, skin.palette.bg);
            let [start, end] = editor.display(Band::Trim);
            let [a, b] = editor.display(Band::Fade);
            let base = bounds.y + bounds.h * 0.9;
            let top = bounds.y + bounds.h * 0.1;
            let points = [(start, base), (a, top), (b, top), (end, base)].map(|(p, y)| Pt {
                x: frame.axis.x(bounds, p),
                y,
            });
            for pair in points.windows(2) {
                layer.stroke_line(pair[0], pair[1], skin.palette.accent, 2.);
            }
            Ok(())
        }) {
            self.editor = Err(error);
            list.fill_rect(bounds, skin.palette.danger);
        }
    }

    fn repaint(&self) -> Repaint {
        self.repaint
    }
}

fn publish(edit: Edit) -> UiEvent {
    let (phase, handle, value) = match edit {
        Edit::Preview(change) => (
            "preview",
            change.handle,
            WriteValue::Range(change.pair[0], change.pair[1]),
        ),
        Edit::Commit(change) => (
            "commit",
            change.handle,
            WriteValue::Range(change.pair[0], change.pair[1]),
        ),
        Edit::Cancel(_, handle) => ("cancel", handle, WriteValue::Trigger),
    };
    UiEvent::Write {
        key: format!("gallery.region.{phase}.{:?}.{:?}", handle.band, handle.edge),
        value,
    }
}

#[cfg(test)]
#[path = "../../kithara-ui/tests/parity/pair_skins.rs"]
mod pair_skins;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use kithara_ui::draw::{DrawCmd, Paint};

    use super::*;

    #[kithara::test]
    fn gallery_two_axis_handles_change_color_with_the_skin() {
        for (kind, rectangle) in [("two-axis", false), ("two-axis-rect", true)] {
            let control = pair(rectangle);
            let colors = pair_skins::skins().map(|skin| {
                let mut list = DrawListBuilder::default();
                control.draw(
                    &mut list,
                    Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 140.0,
                        h: 100.0,
                    },
                    skin.custom(kind),
                );
                let drawing = list.finish();
                let Some(DrawCmd::Fill {
                    paint: Paint::Solid(color),
                    ..
                }) = drawing.commands().iter().rev().nth(1)
                else {
                    panic!("handle")
                };
                *color
            });
            assert_ne!(colors[0], colors[1], "{kind}");
        }
    }
}
