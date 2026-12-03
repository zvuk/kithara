use kithara_platform::sync::Arc;
use kithara_test_utils::kithara;

use super::{
    bars,
    strips::{StripGeometry, StripRequest, StripScope, WaveBuckets, WaveStrips, rgba_bytes},
    zoom_math::max_bucket,
};
use crate::{
    builtin,
    draw::{DrawCmd, DrawListBuilder, Geom, Paint, Rect, Rgba},
    render::{WaveBands, WaveBucket},
};

fn colors() -> [Rgba; 4] {
    [0.2, 0.4, 0.6, 0.8].map(|r| Rgba {
        r,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    })
}

fn column(bucket: WaveBucket, bands: WaveBands) -> Vec<(Rect, Rgba)> {
    let mut list = DrawListBuilder::default();
    bars::draw_column(
        &mut list,
        Rect {
            x: 0.0,
            y: 0.0,
            w: 12.0,
            h: 514.0,
        },
        6.0,
        bucket,
        builtin::skin().wave,
        bands,
        colors(),
    );
    let drawn = list.finish();
    let rects: Vec<_> = drawn
        .commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint: Paint::Solid(color),
            } => Some((*rect, *color)),
            _ => None,
        })
        .collect();
    [(0.0_f32, 257.0_f32), (257.0, 514.0)]
        .into_iter()
        .flat_map(|(top, bottom)| {
            rects.iter().filter_map(move |(rect, color)| {
                let y = rect.y.max(top);
                let end = (rect.y + rect.h).min(bottom);
                (end > y).then_some((
                    Rect {
                        y,
                        h: end - y,
                        ..*rect
                    },
                    *color,
                ))
            })
        })
        .collect()
}

#[kithara::test]
fn a_left_only_wave_draws_nothing_below_the_axis() {
    let drawn = column(
        WaveBucket {
            left: [255, 192, 128, 64],
            right: [0; 4],
        },
        WaveBands::Four,
    );
    assert_eq!(drawn.len(), 4);
    for (rect, _) in drawn {
        assert_eq!(rect.y + rect.h, 257.0);
        assert!(rect.y < 257.0);
    }
}

#[kithara::test]
fn a_right_only_wave_draws_nothing_above_the_axis() {
    let drawn = column(
        WaveBucket {
            left: [0; 4],
            right: [255, 192, 128, 64],
        },
        WaveBands::Four,
    );
    assert_eq!(drawn.len(), 4);
    assert!(
        drawn
            .iter()
            .all(|(rect, _)| rect.y == 257.0 && rect.h > 0.0)
    );
}

#[kithara::test]
fn mono_sides_mirror_at_their_own_band_heights() {
    let drawn = column(
        WaveBucket {
            left: [255, 192, 128, 64],
            right: [255, 192, 128, 64],
        },
        WaveBands::Four,
    );
    assert_eq!(drawn.len(), 8);
    for ((upper, uc), (lower, lc)) in drawn[..4].iter().zip(&drawn[4..]) {
        assert_eq!(uc, lc);
        assert_eq!(upper.h, lower.h);
        assert_eq!(upper.y + upper.h, lower.y);
    }
}

#[kithara::test]
fn changing_band_mode_uses_the_same_stereo_buckets() {
    let bucket = WaveBucket {
        left: [255, 64, 192, 32],
        right: [128, 96, 48, 16],
    };
    let four = column(bucket, WaveBands::Four);
    let three = column(bucket, WaveBands::Three);
    assert_eq!(four.len(), 8);
    assert_eq!(three.len(), 6);
    for (side, expected) in [192.0, 96.0].into_iter().enumerate() {
        let mid = three[side * 3..side * 3 + 3]
            .iter()
            .find(|(_, color)| *color == colors()[1])
            .unwrap();
        assert!((mid.0.h - expected).abs() < 0.001);
    }
    assert_eq!(column(bucket, WaveBands::Four), four);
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
    assert_eq!(column(peak, WaveBands::Four).len(), 8);
}

#[kithara::test]
fn hero_strips_switch_band_mode_without_a_new_bucket_revision() {
    let black = Rgba {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    let buckets = [WaveBucket {
        left: [255, 64, 192, 32],
        right: [0; 4],
    }];
    let geom = StripGeometry::new(
        Rect {
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 40.0,
        },
        builtin::skin().wave,
        1.0,
    )
    .unwrap();
    let mut cache = WaveStrips::default();
    let source = cache.bind(WaveBuckets::Borrowed(&buckets));
    let mut request = StripRequest {
        buckets: &buckets,
        scope: StripScope {
            source,
            bands: WaveBands::Four,
            revision: 7,
            bucket_count: buckets.len(),
            zoom_bits: 1.0_f32.to_bits(),
            width_key: 320,
            height_px: geom.height_px,
            bar_px: geom.bar_px,
            gap_px: geom.gap_px,
            inset_px_bits: geom.inset_px.to_bits(),
            bg_rgba: rgba_bytes(black),
        },
        geom,
        norm_width: 1.0,
        first_bar: 0,
        colors: colors(),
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
