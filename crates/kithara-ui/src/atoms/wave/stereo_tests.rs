use kithara_platform::sync::Arc;
use kithara_test_utils::kithara;

use super::{
    layers,
    strips::{StripGeometry, StripRequest, StripScope, WaveBuckets, WaveStrips, rgba_bytes},
    zoom_math::max_bucket,
};
use crate::{
    builtin,
    draw::{DrawCmd, DrawList, DrawListBuilder, Geom, Paint, Rect, Rgba, Verb},
    render::{WaveBandTones, WaveBands, WaveBucket},
};

fn tones() -> [WaveBandTones; 4] {
    [0.2, 0.4, 0.6, 0.8].map(|r| {
        WaveBandTones::new(
            Rgba {
                a: 1.0,
                b: 0.0,
                g: 0.1,
                r,
            },
            Rgba {
                a: 1.0,
                b: 0.0,
                g: 0.2,
                r,
            },
            Rgba {
                a: 1.0,
                b: 0.0,
                g: 0.3,
                r,
            },
        )
    })
}

fn draw_single_bar(bucket: WaveBucket, bands: WaveBands) -> DrawList {
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        Rect {
            h: 514.0,
            w: 12.0,
            x: 0.0,
            y: 0.0,
        },
        layers::OverviewWave {
            bands,
            buckets: &[bucket],
            metrics: builtin::skin().wave,
            played: None,
            tones: tones(),
        },
    );
    list.finish()
}

fn line_rects(list: &DrawList) -> Vec<(Rect, Rgba)> {
    list.commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint: Paint::Solid(color),
            } => Some((*rect, *color)),
            _ => None,
        })
        .collect()
}

fn path_y_bounds(list: &DrawList) -> Vec<(f32, f32, Rgba)> {
    list.commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Path(path),
                paint: Paint::Solid(color),
            } => {
                let mut min_y = f32::INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for verb in path.verbs() {
                    if let Verb::MoveTo(pt) | Verb::LineTo(pt) = verb {
                        min_y = min_y.min(pt.y);
                        max_y = max_y.max(pt.y);
                    }
                }
                (min_y <= max_y).then_some((min_y, max_y, *color))
            }
            _ => None,
        })
        .collect()
}

#[kithara::test]
fn a_left_only_wave_draws_nothing_below_the_axis() {
    let drawn = draw_single_bar(
        WaveBucket {
            left: [255, 192, 128, 64],
            right: [0; 4],
        },
        WaveBands::Four,
    );
    let shapes = path_y_bounds(&drawn);
    let lines = line_rects(&drawn);
    assert_eq!(shapes.len(), 4);
    assert_eq!(lines.len(), 4);
    for (min_y, max_y, _) in shapes {
        assert!(min_y < 257.0);
        assert_eq!(max_y, 257.0);
    }
    for (rect, _) in lines {
        assert!(rect.y < 257.0);
        assert!(rect.y + rect.h <= 257.0);
    }
}

#[kithara::test]
fn a_right_only_wave_draws_nothing_above_the_axis() {
    let drawn = draw_single_bar(
        WaveBucket {
            left: [0; 4],
            right: [255, 192, 128, 64],
        },
        WaveBands::Four,
    );
    let shapes = path_y_bounds(&drawn);
    let lines = line_rects(&drawn);
    assert_eq!(shapes.len(), 4);
    assert_eq!(lines.len(), 4);
    for (min_y, max_y, _) in shapes {
        assert_eq!(min_y, 257.0);
        assert!(max_y > 257.0);
    }
    assert!(
        lines
            .iter()
            .all(|(rect, _)| rect.y >= 257.0 && rect.h > 0.0)
    );
}

#[kithara::test]
fn mono_sides_mirror_at_their_own_band_heights() {
    let drawn = draw_single_bar(
        WaveBucket {
            left: [255, 192, 128, 64],
            right: [255, 192, 128, 64],
        },
        WaveBands::Four,
    );
    let shapes = path_y_bounds(&drawn);
    let lines = line_rects(&drawn);
    assert_eq!(shapes.len(), 8);
    assert_eq!(lines.len(), 8);
    for ((u_min, u_max, uc), (l_min, l_max, lc)) in shapes[..4].iter().zip(&shapes[4..]) {
        assert_eq!(uc, lc);
        assert_eq!(u_max - u_min, l_max - l_min);
        assert_eq!(*u_max, 257.0);
        assert_eq!(*l_min, 257.0);
    }
    for ((upper, uc), (lower, lc)) in lines[..4].iter().zip(&lines[4..]) {
        assert_eq!(uc, lc);
        assert!((upper.h - lower.h).abs() < 1e-4);
        assert!(((257.0 - (upper.y + upper.h)) - (lower.y - 257.0)).abs() < 1e-4);
    }
}

#[kithara::test]
fn changing_band_mode_uses_the_same_stereo_buckets() {
    let bucket = WaveBucket {
        left: [255, 64, 192, 32],
        right: [128, 96, 48, 16],
    };
    let four = draw_single_bar(bucket, WaveBands::Four);
    let three = draw_single_bar(bucket, WaveBands::Three);
    assert_eq!(line_rects(&four).len(), 8);
    assert_eq!(line_rects(&three).len(), 6);
    let three_lines = line_rects(&three);
    let upper_mid = three_lines[..3]
        .iter()
        .find(|(_, color)| *color == tones()[1].line)
        .unwrap();
    let lower_mid = three_lines[3..]
        .iter()
        .find(|(_, color)| *color == tones()[1].line)
        .unwrap();
    assert!(((257.0 - upper_mid.0.y) - 192.0).abs() < 0.001);
    assert!(((lower_mid.0.y + lower_mid.0.h - 257.0) - 96.0).abs() < 0.001);
    assert_eq!(draw_single_bar(bucket, WaveBands::Four), four);
}

#[kithara::test]
fn each_bar_preserves_all_eight_independent_peaks() {
    let buckets = [
        WaveBucket {
            left: [255, 0, 128, 0],
            right: [0, 96, 0, 32],
        },
        WaveBucket {
            left: [0, 192, 0, 64],
            right: [224, 0, 160, 0],
        },
    ];
    let peak = max_bucket(&buckets, 0..2).unwrap();
    assert_eq!(peak.left, [255, 192, 128, 64]);
    assert_eq!(peak.right, [224, 96, 160, 32]);
    assert_eq!(line_rects(&draw_single_bar(peak, WaveBands::Four)).len(), 8);
}

#[kithara::test]
fn hero_strips_switch_band_mode_without_a_new_bucket_revision() {
    let black = Rgba {
        a: 1.0,
        b: 0.0,
        g: 0.0,
        r: 0.0,
    };
    let buckets = [WaveBucket {
        left: [255, 64, 192, 32],
        right: [0; 4],
    }];
    let geom = StripGeometry::new(
        Rect {
            h: 40.0,
            w: 320.0,
            x: 0.0,
            y: 0.0,
        },
        builtin::skin().wave,
        1.0,
    )
    .unwrap();
    let mut cache = WaveStrips::default();
    let source = cache.bind(WaveBuckets::Borrowed(&buckets));
    let mut request = StripRequest {
        geom,
        buckets: &buckets,
        first_bar: 0,
        norm_width: 1.0,
        scope: StripScope {
            source,
            bands: WaveBands::Four,
            bar_px: geom.bar_px,
            bg_rgba: rgba_bytes(black),
            bucket_count: buckets.len(),
            gap_px: geom.gap_px,
            height_px: geom.height_px,
            inset_px_bits: geom.inset_px.to_bits(),
            line_px: geom.line_px,
            lookback_buckets: 41,
            revision: 7,
            rise_bits: 0.2_f32.to_bits(),
            width_key: 320,
            zoom_bits: 1.0_f32.to_bits(),
        },
        tones: tones(),
    };
    let four = cache.strip_images(&request).unwrap()[0].image.clone();
    request.scope.bands = WaveBands::Three;
    let three = cache.strip_images(&request).unwrap()[0].image.clone();
    assert_ne!(four.rgba(), three.rgba());
    for image in [&four, &three] {
        let width = usize::try_from(image.width()).unwrap();
        let height = usize::try_from(image.height()).unwrap();
        let pixels = image.rgba().unwrap();
        assert!(
            pixels[height / 2 * width * 4..]
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == [0, 0, 0, 255])
        );
    }
    request.scope.bands = WaveBands::Four;
    let again = cache.strip_images(&request).unwrap()[0].image.clone();
    assert!(Arc::ptr_eq(four.rgba().unwrap(), again.rgba().unwrap()));
}
