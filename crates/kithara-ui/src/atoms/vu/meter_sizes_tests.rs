use kithara_test_utils::kithara;

use super::{StereoMeter, VerticalVu};
use crate::{
    atoms::knob::{Knob, KnobData},
    builtin,
    draw::{DrawCmd, DrawList, DrawListBuilder, Geom, Paint, Rect, Rgba},
    expand::ControlSpec,
    module::{KnobOrigin, KnobStyle, VuStereoStyle, VuVerticalStyle},
    render::StereoLevels,
    shaping::TextContext,
    size::{Dim, SizeSpec, control_size},
};

mod consts {
    pub(super) const BAR_HEIGHT: f32 = 9.0;
    pub(super) const BAR_MAIN_WIDTH: f32 = 129.0;
    pub(super) const BAR_SHORT_WIDTH: f32 = 99.0;
    pub(super) const BAR_GROWN_MAIN_WIDTH: f32 = 141.0;
    pub(super) const BAR_GROWN_SHORT_WIDTH: f32 = 111.0;
    pub(super) const FADER_WIDTH: f32 = 38.0;
    pub(super) const FADER_LAYOUT_HEIGHT: f32 = 88.0;
    pub(super) const FADER_SIZE_HEIGHT: f32 = 120.0;
    pub(super) const FADER_GROWN_HEIGHT: f32 = 100.0;
    pub(super) const BAR_SEGMENT: f32 = 4.0;
    pub(super) const BAR_GAP: f32 = 1.0;
    pub(super) const FADER_GAP: f32 = 2.0;
    pub(super) const GROWN_REMAINDER: f32 = 2.0;
}

use consts::{
    BAR_GAP, BAR_GROWN_MAIN_WIDTH, BAR_GROWN_SHORT_WIDTH, BAR_HEIGHT, BAR_MAIN_WIDTH, BAR_SEGMENT,
    BAR_SHORT_WIDTH, FADER_GAP, FADER_GROWN_HEIGHT, FADER_LAYOUT_HEIGHT, FADER_SIZE_HEIGHT,
    FADER_WIDTH, GROWN_REMAINDER,
};

fn bounds(w: f32, h: f32) -> Rect {
    Rect {
        h,
        w,
        x: 0.0,
        y: 0.0,
    }
}

fn fill_color(paint: Paint) -> Rgba {
    match paint {
        Paint::Solid(color) => color,
        Paint::Linear { .. } | Paint::Radial { .. } => {
            panic!("meter segments are filled with a solid color")
        }
    }
}

fn filled_rects(list: &DrawList) -> Vec<(Rect, Rgba)> {
    list.commands()
        .iter()
        .filter_map(|command| match command {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint,
            } => Some((*rect, fill_color(*paint))),
            _ => None,
        })
        .collect()
}

fn paint_list(draw: impl FnOnce(&mut DrawListBuilder)) -> DrawList {
    let mut list = DrawListBuilder::default();
    draw(&mut list);
    list.finish()
}

fn stereo_meter() -> StereoMeter {
    StereoMeter::new(builtin::skin())
}

fn vertical_vu() -> VerticalVu {
    VerticalVu::new(true, builtin::skin())
}

fn levels(level: f32) -> StereoLevels {
    StereoLevels {
        l: level,
        r: level,
        volume: 1.0,
    }
}

fn paint_stereo(width: f32, height: f32, data: StereoLevels) -> DrawList {
    let meter = stereo_meter();
    paint_list(|list| meter.paint(list, data, bounds(width, height)))
}

fn paint_fader(width: f32, height: f32, data: StereoLevels) -> DrawList {
    let meter = vertical_vu();
    paint_list(|list| meter.paint(list, data, bounds(width, height)))
}

fn bar_segments(list: &DrawList, area: Rect) -> Vec<(Rect, Rgba)> {
    let skin = builtin::skin_doc();
    filled_rects(list)
        .into_iter()
        .filter(|(rect, _)| {
            let background = *rect == area;
            let carriage = rect.w == skin.vu_stereo.carriage_width && rect.h == area.h;
            !background && !carriage
        })
        .collect()
}

fn fader_segments(list: &DrawList) -> Vec<(Rect, Rgba)> {
    let metrics = builtin::skin_doc().vu_vertical;
    let width = metrics.fader_width - metrics.segment_inset_x * 2.0;
    filled_rects(list)
        .into_iter()
        .filter(|(rect, _)| rect.w == width && rect.h == metrics.segment_height)
        .collect()
}

fn rows_by_y(segments: &[(Rect, Rgba)]) -> Vec<Vec<(Rect, Rgba)>> {
    let mut rows = segments.to_vec();
    rows.sort_by(|left, right| {
        left.0
            .y
            .total_cmp(&right.0.y)
            .then(left.0.x.total_cmp(&right.0.x))
    });
    let mut grouped: Vec<Vec<(Rect, Rgba)>> = Vec::new();
    for segment in rows {
        match grouped.last_mut() {
            Some(row) if row[0].0.y == segment.0.y => row.push(segment),
            _ => grouped.push(vec![segment]),
        }
    }
    grouped
}

fn rects_only(segments: &[(Rect, Rgba)]) -> Vec<Rect> {
    let mut rects: Vec<Rect> = segments.iter().map(|(rect, _)| *rect).collect();
    rects.sort_by(|left, right| left.y.total_cmp(&right.y).then(left.x.total_cmp(&right.x)));
    rects
}

fn assert_bar_row_gaps(row: &[(Rect, Rgba)]) {
    for window in row.windows(2) {
        let gap = window[1].0.x - (window[0].0.x + BAR_SEGMENT);
        assert_eq!(gap, BAR_GAP);
    }
}

fn assert_fader_gaps(segments: &[(Rect, Rgba)]) {
    let mut ordered = segments.to_vec();
    ordered.sort_by(|left, right| left.0.y.total_cmp(&right.0.y));
    for window in ordered.windows(2) {
        let gap = window[1].0.y - (window[0].0.y + BAR_SEGMENT);
        assert_eq!(gap, FADER_GAP);
    }
}

fn highest_lit_color(row: &[(Rect, Rgba)], inset: Rgba) -> Rgba {
    row.iter()
        .rev()
        .find(|(_, color)| *color != inset)
        .map(|(_, color)| *color)
        .expect("a lit meter has a highest lit segment")
}

fn expected_zone(index: usize, count: usize, success_end: usize, warning_end: usize) -> Rgba {
    let palette = &builtin::skin().palette;
    if index < success_end {
        palette.success
    } else if index < warning_end {
        palette.warning
    } else {
        assert!(index < count);
        palette.danger
    }
}

fn paint_knob(area: Rect, value: f32) -> DrawList {
    let knob = Knob::new(KnobStyle::Default, KnobOrigin::Center, builtin::skin());
    paint_list(|list| {
        knob.paint(
            list,
            &mut TextContext::new().expect("text context"),
            &KnobData {
                value: Some(value),
                disabled: false,
                label: None,
            },
            area,
        );
    })
}

fn dial_geometry(list: &DrawList) -> Vec<(f32, f32, f32)> {
    list.commands()
        .iter()
        .filter_map(|command| match command {
            DrawCmd::Fill {
                geom: Geom::Circle { center, radius },
                ..
            }
            | DrawCmd::Stroke {
                geom: Geom::Circle { center, radius },
                ..
            }
            | DrawCmd::Stroke {
                geom: Geom::Arc { center, radius, .. },
                ..
            } => Some((center.x, center.y, *radius)),
            _ => None,
        })
        .collect()
}

fn assert_dial_inside(list: &DrawList, area: Rect) {
    for command in list.commands() {
        let (center, radius, pad) = match command {
            DrawCmd::Fill {
                geom: Geom::Circle { center, radius },
                ..
            } => (*center, *radius, 0.0),
            DrawCmd::Stroke {
                geom: Geom::Circle { center, radius },
                pen,
                ..
            }
            | DrawCmd::Stroke {
                geom: Geom::Arc { center, radius, .. },
                pen,
                ..
            } => (*center, *radius, pen.width / 2.0),
            _ => continue,
        };
        let reach = radius + pad;
        assert!(center.x - reach >= area.x);
        assert!(center.x + reach <= area.x + area.w);
        assert!(center.y - reach >= area.y);
        assert!(center.y + reach <= area.y + area.h);
    }
}

#[kithara::test]
fn bar_meter_segments_are_4x4_with_1px_gap() {
    let area = bounds(BAR_MAIN_WIDTH, BAR_HEIGHT);
    let list = paint_stereo(BAR_MAIN_WIDTH, BAR_HEIGHT, levels(0.5));
    let segments = bar_segments(&list, area);
    let rows = rows_by_y(&segments);

    assert_eq!(segments.len(), 52);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].len(), 26);
    assert_eq!(rows[1].len(), 26);
    for (rect, _) in &segments {
        assert_eq!(rect.w, BAR_SEGMENT);
        assert_eq!(rect.h, BAR_SEGMENT);
    }
    for row in &rows {
        assert_bar_row_gaps(row);
    }
    assert_eq!(rows[1][0].0.y - (rows[0][0].0.y + BAR_SEGMENT), BAR_GAP);
}

#[kithara::test]
fn fader_meter_segments_are_4px_with_2px_gap() {
    for (height, count) in [(FADER_LAYOUT_HEIGHT, 15), (FADER_SIZE_HEIGHT, 20)] {
        let list = paint_fader(FADER_WIDTH, height, levels(0.5));
        let segments = fader_segments(&list);

        assert_eq!(segments.len(), count);
        for (rect, _) in &segments {
            assert_eq!(rect.h, BAR_SEGMENT);
        }
        assert_fader_gaps(&segments);
    }
}

#[kithara::test]
fn added_length_adds_whole_segments_without_scaling() {
    for (from_width, to_width, from_count, to_count) in [
        (BAR_MAIN_WIDTH, BAR_GROWN_MAIN_WIDTH, 26, 28),
        (BAR_SHORT_WIDTH, BAR_GROWN_SHORT_WIDTH, 20, 22),
    ] {
        let from_area = bounds(from_width, BAR_HEIGHT);
        let to_area = bounds(to_width, BAR_HEIGHT);
        let from_rows = rows_by_y(&bar_segments(
            &paint_stereo(from_width, BAR_HEIGHT, levels(0.5)),
            from_area,
        ));
        let to_segments = bar_segments(&paint_stereo(to_width, BAR_HEIGHT, levels(0.5)), to_area);
        let to_rows = rows_by_y(&to_segments);

        assert_eq!(from_rows[0].len(), from_count);
        assert_eq!(to_rows.len(), 2);
        for row in &to_rows {
            assert_eq!(row.len(), to_count);
            for (rect, _) in row {
                assert_eq!(rect.w, BAR_SEGMENT);
                assert_eq!(rect.h, BAR_SEGMENT);
            }
            assert_bar_row_gaps(row);
            let last = row.last().expect("a grown bar still has segments").0;
            assert!(last.x + last.w < to_area.x + to_area.w);
            assert_eq!(to_area.x + to_area.w - (last.x + last.w), GROWN_REMAINDER);
        }
    }

    let from = fader_segments(&paint_fader(FADER_WIDTH, FADER_LAYOUT_HEIGHT, levels(0.5)));
    let grown_area = bounds(FADER_WIDTH, FADER_GROWN_HEIGHT);
    let grown = fader_segments(&paint_fader(FADER_WIDTH, FADER_GROWN_HEIGHT, levels(0.5)));

    assert_eq!(from.len(), 15);
    assert_eq!(grown.len(), 17);
    for (rect, _) in &grown {
        assert_eq!(rect.h, BAR_SEGMENT);
    }
    assert_fader_gaps(&grown);
    let top = grown
        .iter()
        .map(|(rect, _)| rect.y)
        .min_by(f32::total_cmp)
        .expect("a grown fader still has segments");
    assert!(top >= grown_area.y);
    assert!(top - grown_area.y < BAR_SEGMENT + FADER_GAP);
}

#[kithara::test]
fn zone_borders_at_70_and_86_percent_for_20_and_26_segments() {
    let skin_doc = builtin::skin_doc();
    let palette = &builtin::skin().palette;

    assert_eq!(skin_doc.vu_stereo.warning_threshold, 0.70);
    assert_eq!(skin_doc.vu_stereo.danger_threshold, 0.86);
    assert_eq!(skin_doc.vu_vertical.warning_threshold, 0.70);
    assert_eq!(skin_doc.vu_vertical.danger_threshold, 0.86);

    for (width, count, success_end, warning_end) in
        [(BAR_SHORT_WIDTH, 20, 14, 17), (BAR_MAIN_WIDTH, 26, 18, 22)]
    {
        let area = bounds(width, BAR_HEIGHT);
        let full = rows_by_y(&bar_segments(
            &paint_stereo(width, BAR_HEIGHT, levels(1.0)),
            area,
        ));
        let silent = rows_by_y(&bar_segments(
            &paint_stereo(width, BAR_HEIGHT, levels(0.0)),
            area,
        ));

        assert_eq!(full.len(), 2);
        for row in &full {
            assert_eq!(row.len(), count);
            for (index, (_, color)) in row.iter().enumerate() {
                assert_eq!(
                    *color,
                    expected_zone(index, count, success_end, warning_end)
                );
            }
        }
        for row in &silent {
            assert_eq!(row.len(), count);
            for (_, color) in row {
                assert_eq!(*color, palette.bg_inset);
            }
        }
    }

    for level in [
        0.50, 0.69, 0.70, 0.71, 0.72, 0.75, 0.85, 0.86, 0.87, 0.90, 1.00,
    ] {
        let main = rows_by_y(&bar_segments(
            &paint_stereo(BAR_MAIN_WIDTH, BAR_HEIGHT, levels(level)),
            bounds(BAR_MAIN_WIDTH, BAR_HEIGHT),
        ));
        let short = rows_by_y(&bar_segments(
            &paint_stereo(BAR_SHORT_WIDTH, BAR_HEIGHT, levels(level)),
            bounds(BAR_SHORT_WIDTH, BAR_HEIGHT),
        ));
        let expected = if level <= skin_doc.vu_stereo.warning_threshold {
            palette.success
        } else if level <= skin_doc.vu_stereo.danger_threshold {
            palette.warning
        } else {
            palette.danger
        };
        assert_eq!(main[0].len(), 26);
        assert_eq!(short[0].len(), 20);
        assert_eq!(highest_lit_color(&main[0], palette.bg_inset), expected);
        assert_eq!(highest_lit_color(&main[1], palette.bg_inset), expected);
        assert_eq!(highest_lit_color(&short[0], palette.bg_inset), expected);
        assert_eq!(highest_lit_color(&short[1], palette.bg_inset), expected);
    }
}

#[kithara::test]
fn bar_meter_supports_one_or_two_rows_never_more() {
    let meter = stereo_meter();
    let area = bounds(BAR_MAIN_WIDTH, BAR_HEIGHT);

    for (rows, expected) in [
        (&[0.5][..], 26),
        (&[0.5, 0.5][..], 52),
        (&[0.5, 0.5, 0.5][..], 52),
    ] {
        let list = paint_list(|list| meter.paint_rows(list, rows, area));
        let segments = filled_rects(&list)
            .into_iter()
            .filter(|(rect, _)| rect.w == BAR_SEGMENT && rect.h == BAR_SEGMENT)
            .collect::<Vec<_>>();
        assert_eq!(segments.len(), expected);
        assert_eq!(rows_by_y(&segments).len(), expected / 26);
    }
}

#[kithara::test]
fn stated_skin_sizes_match_each_place() {
    let skin_doc = builtin::skin_doc();

    assert_eq!(
        skin_doc.vu_stereo.size,
        SizeSpec::new(Dim::Fixed(129.0), Dim::Fixed(9.0))
    );
    assert_eq!(
        skin_doc.vu_stereo.recorder_size,
        SizeSpec::new(Dim::Fixed(79.0), Dim::Fixed(17.0))
    );
    assert_eq!(
        skin_doc.vu_vertical.layout_size,
        SizeSpec::new(Dim::Fixed(38.0), Dim::Fixed(88.0))
    );
    assert_eq!(
        skin_doc.vu_vertical.size,
        SizeSpec::new(Dim::Fixed(38.0), Dim::Fixed(120.0))
    );
    assert_eq!(
        skin_doc.knob.medium_size,
        SizeSpec::new(Dim::Fixed(34.0), Dim::Fixed(45.0))
    );
    assert_eq!(
        skin_doc.knob.large_size,
        SizeSpec::new(Dim::Fixed(38.0), Dim::Fixed(49.0))
    );
    assert_eq!(
        control_size(
            &ControlSpec::VuStereo {
                style: VuStereoStyle::Main,
            },
            skin_doc,
        ),
        skin_doc.vu_stereo.size
    );
    assert_eq!(
        control_size(
            &ControlSpec::VuStereo {
                style: VuStereoStyle::Recorder,
            },
            skin_doc,
        ),
        skin_doc.vu_stereo.recorder_size
    );
    assert_eq!(
        control_size(
            &ControlSpec::VuVertical {
                ticks: true,
                style: VuVerticalStyle::Standalone,
            },
            skin_doc,
        ),
        skin_doc.vu_vertical.size
    );
    assert_eq!(
        control_size(
            &ControlSpec::VuVertical {
                ticks: true,
                style: VuVerticalStyle::Layout,
            },
            skin_doc,
        ),
        skin_doc.vu_vertical.layout_size
    );
    for (style, size) in [
        (KnobStyle::Small, skin_doc.knob.small_size),
        (KnobStyle::Default, skin_doc.knob.size),
        (KnobStyle::Medium, skin_doc.knob.medium_size),
        (KnobStyle::Large, skin_doc.knob.large_size),
    ] {
        let knob = ControlSpec::Knob {
            style,
            label: None,
            origin: KnobOrigin::Center,
            resets: false,
            disabled: None,
            hint: None,
        };
        assert_eq!(control_size(&knob, skin_doc), size);
    }
}

#[kithara::test]
fn knob_with_level_measures_as_plain_knob() {
    for area in [bounds(34.0, 45.0), bounds(38.0, 49.0)] {
        let baseline = paint_knob(area, 0.0);
        let baseline_dial = dial_geometry(&baseline);
        assert!(!baseline_dial.is_empty());
        assert_dial_inside(&baseline, area);

        for value in [0.5, 1.0] {
            let painted = paint_knob(area, value);
            assert_eq!(dial_geometry(&painted), baseline_dial);
            assert_dial_inside(&painted, area);
        }
    }
}

#[kithara::test]
fn meter_rectangle_is_unchanged_at_every_level() {
    let skin_doc = builtin::skin_doc();
    let stereo_size = control_size(
        &ControlSpec::VuStereo {
            style: VuStereoStyle::Main,
        },
        skin_doc,
    );
    let fader_size = control_size(
        &ControlSpec::VuVertical {
            ticks: true,
            style: VuVerticalStyle::Standalone,
        },
        skin_doc,
    );

    for (w, h, stereo) in [
        (BAR_MAIN_WIDTH, BAR_HEIGHT, true),
        (FADER_WIDTH, FADER_LAYOUT_HEIGHT, false),
        (FADER_WIDTH, FADER_SIZE_HEIGHT, false),
    ] {
        let area = bounds(w, h);
        let sample = |data: StereoLevels| {
            if stereo {
                rects_only(&bar_segments(&paint_stereo(w, h, data), area))
            } else {
                rects_only(&fader_segments(&paint_fader(w, h, data)))
            }
        };
        let baseline = sample(levels(0.0));
        for data in [
            levels(0.5),
            levels(1.0),
            levels(1.5),
            StereoLevels {
                l: 1.0,
                r: 1.0,
                volume: 0.0,
            },
        ] {
            assert_eq!(sample(data), baseline);
            assert_eq!(
                control_size(
                    &ControlSpec::VuStereo {
                        style: VuStereoStyle::Main,
                    },
                    skin_doc,
                ),
                stereo_size
            );
            assert_eq!(
                control_size(
                    &ControlSpec::VuVertical {
                        ticks: true,
                        style: VuVerticalStyle::Standalone,
                    },
                    skin_doc,
                ),
                fader_size
            );
        }
    }
}

#[kithara::test]
fn recorder_rows_round_independently_without_a_carriage() {
    let skin = builtin::skin();
    let meter = StereoMeter::recorder(skin);
    let palette = &skin.palette;
    let area = bounds(79.0, 17.0);
    for (l, r, lit) in [
        (0.0, 0.0, [0, 0]),
        (0.71, 0.86, [14, 17]),
        (0.75, 0.88, [15, 18]),
        (0.025, 1.2, [1, 20]),
    ] {
        let data = StereoLevels { l, r, volume: 0.5 };
        let list = paint_list(|list| meter.paint(list, data, area));
        let fills = filled_rects(&list);
        assert_eq!(fills.len(), 41);
        for (row, count) in fills[1..].as_chunks::<20>().0.iter().zip(lit) {
            for (i, (rect, color)) in row.iter().enumerate() {
                assert_eq!((rect.w, rect.h), (3.0, 8.0));
                if i > 0 {
                    assert_eq!(rect.x - row[i - 1].0.x, 4.0);
                }
                let expected = match i {
                    _ if i >= count => palette.bg_inset,
                    0..=13 => palette.success,
                    14..=16 => palette.warning,
                    _ => palette.danger,
                };
                assert_eq!(*color, expected);
            }
        }
        assert_eq!(fills[21].0.y - fills[1].0.y, 9.0);
    }
}
