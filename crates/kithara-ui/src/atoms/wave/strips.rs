use std::{collections::HashMap, ops::Range};

use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::{
    bars::layers,
    zoom_math::{bar_bucket_range, max_bucket},
};
use crate::{
    draw::{Image, ImageId, Rect, Rgba},
    render::{WaveBands, WaveBucket},
    skin::WaveSkin,
};

pub(crate) mod consts {
    /// Bars rasterised into each cached strip before the one-bar overlap pad on
    /// either side. Sized so even a 3x Retina strip stays well below `iced_wgpu`'s
    /// 2048 px texture atlas limit.
    pub(crate) const STRIP_BARS: i64 = 128;

    /// One extra bar rasterised on each side of a strip so integer device-pixel
    /// clip boundaries never sample across a texture edge.
    pub(crate) const STRIP_PAD_BARS: i64 = 1;

    pub(super) const TOTAL_STRIP_BARS: u32 = 130;
}

/// Device-pixel geometry of a strip for one wave box and display scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StripGeometry {
    pub(crate) bar_px: u32,
    pub(crate) gap_px: u32,
    pub(crate) pitch_px: u32,
    pub(crate) height_px: u32,
    pub(crate) scale: f32,
    pub(crate) step_logical: f32,
    pub(crate) height_logical: f32,
    pub(crate) inset_px: f32,
}

impl StripGeometry {
    pub(crate) fn new(bounds: Rect, metrics: WaveSkin, scale: f32) -> Option<Self> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        if bounds.w <= 0.0 || bounds.h <= 0.0 || metrics.bar_width <= 0.0 {
            return None;
        }
        let bar_px: u32 = (metrics.bar_width * scale).round().max(1.0).as_();
        let gap_px: u32 = if metrics.bar_gap > 0.0 {
            (metrics.bar_gap * scale).round().max(1.0).as_()
        } else {
            0
        };
        let pitch_px = bar_px.saturating_add(gap_px);
        let height_px: u32 = (bounds.h * scale).round().max(1.0).as_();
        let pitch_f: f32 = pitch_px.as_();
        let height_f: f32 = height_px.as_();
        Some(Self {
            bar_px,
            gap_px,
            pitch_px,
            height_px,
            scale,
            step_logical: pitch_f / scale,
            height_logical: height_f / scale,
            inset_px: (metrics.content_inset * scale).max(0.0),
        })
    }

    pub(crate) fn strip_width_px(self) -> u32 {
        consts::TOTAL_STRIP_BARS.saturating_mul(self.pitch_px)
    }

    pub(crate) fn strip_width_logical(self) -> f32 {
        let width_f: f32 = self.strip_width_px().as_();
        width_f / self.scale
    }
}

/// Shared key fields across every strip of the current waveform view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct StripScope {
    pub(crate) bands: WaveBands,
    pub(crate) revision: u64,
    pub(crate) bucket_count: usize,
    pub(crate) zoom_bits: u32,
    pub(crate) width_key: u32,
    pub(crate) height_px: u32,
    pub(crate) bar_px: u32,
    pub(crate) gap_px: u32,
    pub(crate) inset_px_bits: u32,
    pub(crate) bg_rgba: [u8; 4],
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct StripKey {
    scope: StripScope,
    first_bar: i64,
    colors_rgba: [[u8; 4]; 4],
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct MarkKey {
    width_px: u32,
    rgba: [u8; 4],
}

/// Retained strip and mark image cache owned by one wave atom instance.
#[derive(Default)]
pub(crate) struct WaveStrips {
    strips: HashMap<StripKey, Image>,
    marks: HashMap<MarkKey, Image>,
}

/// Inputs needed to rasterise or fetch one strip.
pub(crate) struct StripRequest<'wave> {
    pub(crate) buckets: &'wave [WaveBucket],
    pub(crate) scope: StripScope,
    pub(crate) geom: StripGeometry,
    pub(crate) norm_width: f32,
    pub(crate) first_bar: i64,
    pub(crate) colors: [Rgba; 4],
}

impl WaveStrips {
    pub(crate) fn strip_image(&mut self, request: &StripRequest<'_>) -> Option<Image> {
        let colors_rgba = request.colors.map(rgba_bytes);
        let key = StripKey {
            scope: request.scope,
            first_bar: request.first_bar,
            colors_rgba,
        };
        if let Some(cached) = self.strips.get(&key) {
            return Some(cached.clone());
        }
        let image = rasterise_strip(request, key)?;
        self.strips.insert(key, image.clone());
        Some(image)
    }

    /// Retains only strips for the active scope within `[min_bar, max_bar]`.
    pub(crate) fn prune(&mut self, scope: StripScope, min_bar: i64, max_bar: i64) {
        self.strips.retain(|key, _| {
            key.scope == scope && key.first_bar >= min_bar && key.first_bar <= max_bar
        });
    }

    /// Cached `(width_px + 2) x 1` image for a sub-pixel vertical mark.
    ///
    /// Border texels carry the mark's RGB with zero alpha so linear sampling
    /// produces exact analytical coverage with no dark fringing on straight-
    /// alpha backends.
    pub(crate) fn mark_image(&mut self, width_px: u32, color: Rgba) -> Option<Image> {
        let width_px = width_px.max(1);
        let rgba = rgba_bytes(color);
        let key = MarkKey { width_px, rgba };
        if let Some(cached) = self.marks.get(&key) {
            return Some(cached.clone());
        }
        let total_w = width_px.checked_add(2)?;
        let border = [rgba[0], rgba[1], rgba[2], 0];
        let total_w_usize = usize::try_from(total_w).ok()?;
        let pixels: Arc<[u8]> = (0..total_w_usize)
            .flat_map(|col| {
                if col == 0 || col + 1 == total_w_usize {
                    border
                } else {
                    rgba
                }
            })
            .collect();
        let id = ImageId::new(&format!(
            "wave-mark:{width_px}:{:02x}{:02x}{:02x}{:02x}",
            rgba[0], rgba[1], rgba[2], rgba[3]
        ));
        let image = Image::pixels(id, total_w, 1, pixels)?;
        self.marks.insert(key, image.clone());
        Some(image)
    }

    #[cfg(test)]
    pub(crate) fn strip_count(&self) -> usize {
        self.strips.len()
    }
}

pub(crate) fn rgba_bytes(color: Rgba) -> [u8; 4] {
    [
        channel_byte(color.r),
        channel_byte(color.g),
        channel_byte(color.b),
        channel_byte(color.a),
    ]
}

fn channel_byte(channel: f32) -> u8 {
    (channel.clamp(0.0, 1.0) * 255.0).round().as_()
}

fn blend_opaque(dst: &mut [u8], src: [u8; 4], coverage: f32) {
    let alpha = (f32::from(src[3]) / 255.0) * coverage.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    if alpha >= 1.0 - 1e-4 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    for idx in 0..3 {
        let blended = f32::from(src[idx]).mul_add(alpha, f32::from(dst[idx]) * inv);
        dst[idx] = blended.round().clamp(0.0, 255.0).as_();
    }
    dst[3] = 255;
}

fn rasterise_band(buf: &mut [u8], width: usize, x: Range<usize>, y: Range<f32>, color: [u8; 4]) {
    let rows = buf.chunks_exact_mut(width * 4);
    let height: f32 = rows.len().as_();
    let y_start: usize = y.start.floor().max(0.0).as_();
    let y_end: usize = y.end.ceil().min(height).as_();
    for (row, pixels) in rows.enumerate().take(y_end).skip(y_start) {
        let yf: f32 = row.as_();
        let coverage = ((yf + 1.0).min(y.end) - yf.max(y.start)).clamp(0.0, 1.0);
        // Pixels in a bar row share the same blend history.
        let pixels = pixels[x.start * 4..x.end * 4].as_chunks_mut::<4>().0;
        if let Some((first, rest)) = pixels.split_first_mut() {
            blend_opaque(first, color, coverage);
            rest.fill(*first);
        }
    }
}

fn rasterise_strip(request: &StripRequest<'_>, key: StripKey) -> Option<Image> {
    let geom = request.geom;
    let width_px = geom.strip_width_px();
    let height_px = geom.height_px;
    let width_usize = usize::try_from(width_px).ok()?;
    let height_usize = usize::try_from(height_px).ok()?;
    let pixel_count = width_usize.checked_mul(height_usize)?;

    let bg = [
        request.scope.bg_rgba[0],
        request.scope.bg_rgba[1],
        request.scope.bg_rgba[2],
        255,
    ];
    let mut pixels: Arc<[u8]> = std::iter::repeat_n(bg, pixel_count).flatten().collect();
    let buf = Arc::get_mut(&mut pixels)?;

    let height_f: f32 = height_px.as_();
    let available_h = (height_f / 2.0 - geom.inset_px).max(0.0);
    let pitch_usize = usize::try_from(geom.pitch_px).ok()?;
    let bar_usize = usize::try_from(geom.bar_px).ok()?;
    let start_bar = request.first_bar - consts::STRIP_PAD_BARS;
    let total_bars = usize::try_from(consts::TOTAL_STRIP_BARS).ok()?;

    for slot in 0..total_bars {
        let bar = start_bar + i64::try_from(slot).ok()?;
        let range = bar_bucket_range(bar, request.norm_width, request.buckets.len());
        let Some(bucket) = max_bucket(request.buckets, range) else {
            continue;
        };
        let x0 = slot * pitch_usize;
        let x1 = x0 + bar_usize;
        for (side, above) in [(bucket.left, true), (bucket.right, false)] {
            for (level, color) in layers(side, request.scope.bands, key.colors_rgba) {
                let band_h = f32::from(level) / 255.0 * available_h;
                if band_h <= 0.0 {
                    continue;
                }
                let axis = height_f / 2.0;
                let (top, bot) = if above {
                    (axis - band_h, axis)
                } else {
                    (axis, axis + band_h)
                };
                rasterise_band(buf, width_usize, x0..x1, top..bot, color);
            }
        }
    }

    let id = ImageId::new(&format!("wave-strip:{key:?}"));
    Image::pixels(id, width_px, height_px, pixels)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::builtin;

    fn sample_scope(geom: StripGeometry, bg: Rgba) -> StripScope {
        StripScope {
            bands: WaveBands::Three,
            revision: 1,
            bucket_count: 64,
            zoom_bits: 0.12_f32.to_bits(),
            width_key: 320,
            height_px: geom.height_px,
            bar_px: geom.bar_px,
            gap_px: geom.gap_px,
            inset_px_bits: geom.inset_px.to_bits(),
            bg_rgba: rgba_bytes(bg),
        }
    }

    #[kithara::test]
    fn bar_rows_preserve_fractional_alpha_layers() {
        let background = [20, 30, 40, 255];
        for bar_width in [1, 3, 6] {
            let width = bar_width + 2;
            let mut pixels = vec![background; width * 2].into_flattened();
            let x = 1..bar_width + 1;

            rasterise_band(
                &mut pixels,
                width,
                x.clone(),
                0.25..0.75,
                [200, 100, 50, 128],
            );
            rasterise_band(&mut pixels, width, x, 0.0..1.0, [100, 200, 220, 192]);

            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let expected = if (1..=bar_width).contains(&index) {
                    [91, 162, 176, 255]
                } else {
                    background
                };
                assert_eq!(*pixel, expected, "bar_width={bar_width} pixel={index}");
            }
        }
    }

    #[kithara::test]
    fn strip_places_bar_edges_on_device_pixels_with_empty_gaps() {
        let skin = builtin::skin();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 40.0,
        };
        let bg = Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let white = Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        let buckets = vec![
            WaveBucket {
                left: [255, 255, 255, 255],
                right: [255, 255, 255, 255]
            };
            64
        ];

        for scale in [1.0_f32, 2.0_f32, 3.0_f32] {
            let geom = StripGeometry::new(bounds, skin.wave, scale).expect("valid strip geometry");
            assert!(
                geom.strip_width_px() <= 2046,
                "strip width {} at scale {scale} must fit iced_wgpu's 2048 atlas",
                geom.strip_width_px()
            );
            let mut cache = WaveStrips::default();
            let req = StripRequest {
                buckets: &buckets,
                scope: sample_scope(geom, bg),
                geom,
                norm_width: 0.015_625,
                first_bar: 0,
                colors: [white; 4],
            };
            let image = cache.strip_image(&req).expect("strip must rasterise");
            let rgba = image.rgba().expect("strip has RGBA bytes");
            let width = usize::try_from(image.width()).unwrap();
            let mid_y = usize::try_from(image.height() / 2).unwrap();
            let pitch = usize::try_from(geom.pitch_px).unwrap();
            let bar_w = usize::try_from(geom.bar_px).unwrap();

            // Slot 1 is bar 0 (slot 0 is pad bar -1, off-track).
            for col in 0..pitch {
                let x = pitch + col;
                let at = (mid_y * width + x) * 4;
                let expected = if col < bar_w {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(&rgba[at..at + 4], &expected, "scale={scale} col={col}");
            }
        }
    }

    #[kithara::test]
    fn strip_cache_reuses_built_strip_and_prunes_out_of_window() {
        let skin = builtin::skin();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 40.0,
        };
        let geom = StripGeometry::new(bounds, skin.wave, 1.0).expect("valid geometry");
        let bg = Rgba {
            r: 0.1,
            g: 0.1,
            b: 0.1,
            a: 1.0,
        };
        let white = Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        let buckets = vec![
            WaveBucket {
                left: [128, 128, 128, 128],
                right: [128, 128, 128, 128]
            };
            64
        ];
        let scope = sample_scope(geom, bg);
        let mut cache = WaveStrips::default();
        let req = StripRequest {
            buckets: &buckets,
            scope,
            geom,
            norm_width: 0.015_625,
            first_bar: 0,
            colors: [white; 4],
        };
        let first = cache.strip_image(&req).expect("first build");
        let second = cache.strip_image(&req).expect("cache hit");
        assert!(Arc::ptr_eq(
            first.rgba().expect("rgba"),
            second.rgba().expect("rgba")
        ));
        assert_eq!(cache.strip_count(), 1);

        cache.prune(scope, consts::STRIP_BARS, consts::STRIP_BARS * 2);
        assert_eq!(cache.strip_count(), 0);
    }

    #[kithara::test]
    fn strip_preserves_fractional_band_height() {
        let skin = builtin::skin();
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            w: 320.0,
            h: 40.0,
        };
        let geom = StripGeometry::new(bounds, skin.wave, 1.0).expect("valid geometry");
        let bg = Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let white = Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        let buckets = vec![
            WaveBucket {
                left: [131, 0, 0, 0],
                right: [131, 0, 0, 0]
            };
            64
        ];
        let mut cache = WaveStrips::default();
        let req = StripRequest {
            buckets: &buckets,
            scope: sample_scope(geom, bg),
            geom,
            norm_width: 0.015_625,
            first_bar: 0,
            colors: [white; 4],
        };
        let image = cache.strip_image(&req).expect("strip builds");
        let rgba = image.rgba().expect("rgba");
        let width = usize::try_from(image.width()).unwrap();
        let x = usize::try_from(geom.pitch_px).unwrap();
        let has_partial = (0..usize::try_from(image.height()).unwrap()).any(|y| {
            let r = rgba[(y * width + x) * 4];
            r > 0 && r < 255
        });
        assert!(
            has_partial,
            "fractional bar height should retain sub-pixel vertical coverage"
        );
    }
}
