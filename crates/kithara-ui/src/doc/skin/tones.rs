use serde::{Deserialize, Serialize};

use super::{
    palette::{PaletteDoc, parse_color},
    panels::{WavePatch, WaveSkin},
    patch::patch_field,
    primitives::TextRoleSkin,
};
use crate::{
    error::UiDocError,
    ids::SourceUri,
    size::{Dim, SizeSpec},
};

/// Lightness and chroma factors used to derive one waveform layer tone in OKLCH.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WaveToneSkin {
    pub chroma: f32,
    pub lightness: f32,
}

impl WaveSkin {
    /// Checks the tones as derived from each band colour, where a band light
    /// enough to leave sRGB can bring the layers back into one lightness.
    fn check_derived_band_tones(
        &self,
        palette: &PaletteDoc,
        origin: &SourceUri,
    ) -> Result<(), UiDocError> {
        for role in [
            self.band_low_color,
            self.band_mid_color,
            self.band_low_mid_color,
            self.band_high_mid_color,
            self.band_high_color,
        ] {
            let base_rgba =
                parse_color(palette.color(role), origin)?.map(|byte| f32::from(byte) / 255.0);
            let [shape_rgba, line_rgba, hit_rgba] =
                oklch::derive_band_tones(base_rgba, self.shape_tone, self.line_tone, self.hit_tone);
            let shape_l = oklch::srgb_to_oklch([shape_rgba[0], shape_rgba[1], shape_rgba[2]]).l;
            let line_l = oklch::srgb_to_oklch([line_rgba[0], line_rgba[1], line_rgba[2]]).l;
            let hit_l = oklch::srgb_to_oklch([hit_rgba[0], hit_rgba[1], hit_rgba[2]]).l;
            if !shape_l.is_finite() || !line_l.is_finite() || shape_l >= line_l {
                return Err(bad_metric(
                    "wave.shape_tone.lightness",
                    shape_l,
                    "derived shape tone must be darker than line tone",
                    origin,
                ));
            }
            if !line_l.is_finite() || !hit_l.is_finite() || line_l >= hit_l {
                return Err(bad_metric(
                    "wave.hit_tone.lightness",
                    hit_l,
                    "derived hit tone must be lighter than line tone",
                    origin,
                ));
            }
        }
        Ok(())
    }

    /// Takes every field the patch restates, keeping the rest.
    pub(super) fn patch(&mut self, patch: WavePatch) {
        patch_field(&mut self.background, patch.background);
        patch_field(&mut self.band_low_color, patch.band_low_color);
        patch_field(&mut self.band_mid_color, patch.band_mid_color);
        patch_field(&mut self.band_low_mid_color, patch.band_low_mid_color);
        patch_field(&mut self.band_high_mid_color, patch.band_high_mid_color);
        patch_field(&mut self.band_high_color, patch.band_high_color);
        patch_field(&mut self.trough_color, patch.trough_color);
        patch_field(&mut self.grid_color, patch.grid_color);
        patch_field(&mut self.label_color, patch.label_color);
        patch_field(&mut self.played_color, patch.played_color);
        patch_field(&mut self.cache_strip_color, patch.cache_strip_color);
        patch_field(&mut self.coverage_edge_color, patch.coverage_edge_color);
        patch_field(&mut self.coverage_mark_color, patch.coverage_mark_color);
        patch_field(&mut self.cue_badge_background, patch.cue_badge_background);
        patch_field(&mut self.cue_badge_text, patch.cue_badge_text);
        patch_field(&mut self.frame, patch.frame);
        patch_field(&mut self.default_size, patch.default_size);
        patch_field(&mut self.micro_size, patch.micro_size);
        patch_field(&mut self.size, patch.size);
        patch_field(&mut self.overlay, patch.overlay);
        patch_field(&mut self.hit_tone, patch.hit_tone);
        patch_field(&mut self.line_tone, patch.line_tone);
        patch_field(&mut self.shape_tone, patch.shape_tone);
        patch_field(&mut self.attack_lookback_ms, patch.attack_lookback_ms);
        patch_field(&mut self.bar_gap, patch.bar_gap);
        patch_field(&mut self.bar_width, patch.bar_width);
        patch_field(&mut self.cache_strip_alpha, patch.cache_strip_alpha);
        patch_field(&mut self.cache_strip_height, patch.cache_strip_height);
        patch_field(&mut self.content_inset, patch.content_inset);
        patch_field(
            &mut self.coverage_baseline_alpha,
            patch.coverage_baseline_alpha,
        );
        patch_field(&mut self.coverage_hairline, patch.coverage_hairline);
        patch_field(&mut self.coverage_rail_height, patch.coverage_rail_height);
        patch_field(&mut self.coverage_stub_alpha, patch.coverage_stub_alpha);
        patch_field(&mut self.coverage_stub_height, patch.coverage_stub_height);
        patch_field(&mut self.cue_badge_size, patch.cue_badge_size);
        patch_field(&mut self.cue_line_width, patch.cue_line_width);
        patch_field(&mut self.downbeat_alpha, patch.downbeat_alpha);
        patch_field(&mut self.grid_alpha, patch.grid_alpha);
        patch_field(&mut self.grid_width, patch.grid_width);
        patch_field(&mut self.line_width, patch.line_width);
        patch_field(&mut self.loop_bound_width, patch.loop_bound_width);
        patch_field(&mut self.loop_fill_alpha, patch.loop_fill_alpha);
        patch_field(&mut self.overview_played_alpha, patch.overview_played_alpha);
        patch_field(&mut self.played_alpha, patch.played_alpha);
        patch_field(
            &mut self.playhead_marker_height,
            patch.playhead_marker_height,
        );
        patch_field(&mut self.playhead_marker_width, patch.playhead_marker_width);
        patch_field(&mut self.playhead_width, patch.playhead_width);
        patch_field(&mut self.transient_rise, patch.transient_rise);
    }

    pub(super) fn validate(
        &self,
        palette: &PaletteDoc,
        origin: &SourceUri,
    ) -> Result<(), UiDocError> {
        check_unit_share("wave.line_width", self.line_width, origin)?;
        check_unit_share("wave.transient_rise", self.transient_rise, origin)?;
        check_non_negative("wave.attack_lookback_ms", self.attack_lookback_ms, origin)?;
        check_tone("wave.shape_tone", self.shape_tone, origin)?;
        check_tone("wave.line_tone", self.line_tone, origin)?;
        check_tone("wave.hit_tone", self.hit_tone, origin)?;
        if self.shape_tone.lightness >= self.line_tone.lightness {
            return Err(bad_metric(
                "wave.shape_tone.lightness",
                self.shape_tone.lightness,
                "shape tone must be darker than line tone",
                origin,
            ));
        }
        self.check_derived_band_tones(palette, origin)
    }
}

pub(super) fn bad_metric(
    field: &'static str,
    value: f32,
    reason: &'static str,
    origin: &SourceUri,
) -> UiDocError {
    UiDocError::BadSkinMetric {
        field,
        reason,
        value,
        origin: origin.clone(),
    }
}

pub(super) fn check_unit_share(
    field: &'static str,
    value: f32,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    if value.is_finite() && (0.0 < value && value <= 1.0) {
        return Ok(());
    }
    Err(bad_metric(field, value, "expected (0.0, 1.0]", origin))
}

pub(super) fn check_non_negative(
    field: &'static str,
    value: f32,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    if value.is_finite() && value >= 0.0 {
        return Ok(());
    }
    Err(bad_metric(
        field,
        value,
        "expected finite value >= 0.0",
        origin,
    ))
}

pub(super) fn check_positive(
    field: &'static str,
    value: f32,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    if value.is_finite() && value > 0.0 {
        return Ok(());
    }
    Err(bad_metric(
        field,
        value,
        "expected finite value > 0.0",
        origin,
    ))
}

/// Refuses a share that is not between this one and all of it.
pub(super) fn check_share(
    field: &'static str,
    value: f32,
    least: f32,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    if value > least && value < 1.0 {
        return Ok(());
    }
    Err(bad_metric(
        field,
        value,
        "out of order or not below 1.0",
        origin,
    ))
}

/// Refuses a box with a side that is negative, empty or unknown.
pub(super) fn check_box(
    field: &'static str,
    size: SizeSpec,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    for side in [size.w, size.h] {
        match side {
            Dim::Fixed(side) => check_positive(field, side, origin)?,
            Dim::Range { min, max } => {
                check_non_negative(field, min, origin)?;
                if let Some(max) = max {
                    check_positive(field, max, origin)?;
                    if max < min {
                        return Err(bad_metric(field, max, "below the minimum", origin));
                    }
                }
            }
            Dim::Fill | Dim::Shrink => {}
        }
    }
    Ok(())
}

pub(super) fn check_text(
    field: &'static str,
    text: TextRoleSkin,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    check_positive(field, text.size, origin)?;
    if text.spacing.is_finite() {
        return Ok(());
    }
    Err(bad_metric(
        field,
        text.spacing,
        "expected finite spacing",
        origin,
    ))
}

fn check_tone(
    field: &'static str,
    tone: WaveToneSkin,
    origin: &SourceUri,
) -> Result<(), UiDocError> {
    check_unit_share(field, tone.lightness, origin)?;
    check_non_negative(field, tone.chroma, origin)
}

pub(crate) mod oklch {
    use std::f32::consts::TAU;

    use super::WaveToneSkin;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) struct Oklch {
        pub(super) c: f32,
        pub(super) h: f32,
        pub(super) l: f32,
    }

    pub(crate) fn derive_band_tones(
        color: [f32; 4],
        shape: WaveToneSkin,
        line: WaveToneSkin,
        hit: WaveToneSkin,
    ) -> [[f32; 4]; 3] {
        let base = srgb_to_oklch([color[0], color[1], color[2]]);
        let shape_rgb = oklch_to_srgb(Oklch {
            c: base.c * shape.chroma,
            h: base.h,
            l: (base.l * shape.lightness).clamp(0.0, 1.0),
        });
        let line_rgb = if (line.lightness - 1.0).abs() <= f32::EPSILON
            && (line.chroma - 1.0).abs() <= f32::EPSILON
        {
            [color[0], color[1], color[2]]
        } else {
            oklch_to_srgb(Oklch {
                c: base.c * line.chroma,
                h: base.h,
                l: (base.l * line.lightness).clamp(0.0, 1.0),
            })
        };
        let hit_rgb = oklch_to_srgb(Oklch {
            c: base.c * hit.chroma,
            h: base.h,
            l: hit.lightness.clamp(0.0, 1.0),
        });
        [
            [shape_rgb[0], shape_rgb[1], shape_rgb[2], 1.0],
            [line_rgb[0], line_rgb[1], line_rgb[2], 1.0],
            [hit_rgb[0], hit_rgb[1], hit_rgb[2], 1.0],
        ]
    }

    pub(super) fn srgb_to_oklch(rgb: [f32; 3]) -> Oklch {
        let [r, g, b] = rgb.map(srgb_channel_to_linear);
        let l_lms = (0.412_221_5_f32 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
        let m_lms = (0.211_903_5_f32 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
        let s_lms = (0.088_302_46_f32 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
        let l = 0.210_454_26 * l_lms + 0.793_617_8 * m_lms - 0.004_072_047 * s_lms;
        let a = 1.977_998_5 * l_lms - 2.428_592_2 * m_lms + 0.450_593_7 * s_lms;
        let b_ok = 0.025_904_037 * l_lms + 0.782_771_8 * m_lms - 0.808_675_77 * s_lms;
        let c = a.hypot(b_ok);
        let h = if c <= 1e-6 {
            0.0
        } else {
            b_ok.atan2(a).rem_euclid(TAU)
        };
        Oklch { c, h, l }
    }

    fn oklch_to_srgb(oklch: Oklch) -> [f32; 3] {
        const GAMUT_STEPS: usize = 20;

        let l = oklch.l.clamp(0.0, 1.0);
        let c = oklch.c.max(0.0);
        let (sin_h, cos_h) = oklch.h.sin_cos();
        let direct = oklab_to_linear([l, c * cos_h, c * sin_h]);
        let linear = if in_srgb_gamut(direct) {
            direct
        } else {
            let mut lo = 0.0_f32;
            let mut hi = c;
            for _ in 0..GAMUT_STEPS {
                let mid = 0.5 * (lo + hi);
                if in_srgb_gamut(oklab_to_linear([l, mid * cos_h, mid * sin_h])) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            oklab_to_linear([l, lo * cos_h, lo * sin_h])
        };
        linear.map(linear_channel_to_srgb)
    }

    fn srgb_channel_to_linear(channel: f32) -> f32 {
        let u = channel.clamp(0.0, 1.0);
        if u <= 0.040_45 {
            u / 12.92
        } else {
            ((u + 0.055) / 1.055).powf(2.4)
        }
    }

    fn linear_channel_to_srgb(channel: f32) -> f32 {
        let c = channel.clamp(0.0, 1.0);
        if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    }

    fn oklab_to_linear([l_ok, a, b_ok]: [f32; 3]) -> [f32; 3] {
        let l_ = l_ok + 0.396_337_78 * a + 0.215_803_76 * b_ok;
        let m_ = l_ok - 0.105_561_346 * a - 0.063_854_17 * b_ok;
        let s_ = l_ok - 0.089_484_18 * a - 1.291_485_5 * b_ok;
        let l = l_ * l_ * l_;
        let m = m_ * m_ * m_;
        let s = s_ * s_ * s_;
        [
            4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
            -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
            -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
        ]
    }

    fn in_srgb_gamut([r, g, b]: [f32; 3]) -> bool {
        (-1e-5..=1.0 + 1e-5).contains(&r)
            && (-1e-5..=1.0 + 1e-5).contains(&g)
            && (-1e-5..=1.0 + 1e-5).contains(&b)
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{PI, TAU};

    use kithara_test_utils::kithara;

    use super::{
        WaveToneSkin,
        oklch::{derive_band_tones, srgb_to_oklch},
    };
    use crate::{
        builtin,
        doc::skin::{palette::parse_color, parse_skin, parse_skin_over},
        error::UiDocError,
        ids::SourceUri,
        source::SourceResolver,
    };

    fn parse_rgba(hex: &str) -> [f32; 4] {
        let origin = SourceUri("tone-test.kskin.ron".to_owned());
        parse_color(hex, &origin)
            .expect("valid hex color")
            .map(|byte| f32::from(byte) / 255.0)
    }

    fn hue_distance_rad(a: f32, b: f32) -> f32 {
        let diff = (a - b).rem_euclid(TAU);
        diff.min(TAU - diff)
    }

    #[kithara::test]
    fn builtin_skin_sets_the_default_band_colours_and_metrics() {
        let doc = builtin::skin_doc();
        assert_eq!(doc.palette.wave_low, "#d8456b");
        assert_eq!(doc.palette.wave_mid, "#ecc766");
        assert_eq!(doc.palette.wave_low_mid, "#ecc766");
        assert_eq!(doc.palette.wave_high_mid, "#68c4a0");
        assert_eq!(doc.palette.wave_high, "#5aa9f2");
        assert!((doc.wave.line_width - 1.0 / 3.0).abs() < 1e-6);
        assert_eq!(doc.wave.transient_rise, 0.2);
        assert_eq!(doc.wave.attack_lookback_ms, 60.0);
        assert_eq!(
            doc.wave.shape_tone,
            WaveToneSkin {
                chroma: 0.9,
                lightness: 0.7,
            }
        );
        assert_eq!(
            doc.wave.line_tone,
            WaveToneSkin {
                chroma: 1.0,
                lightness: 1.0,
            }
        );
        assert_eq!(
            doc.wave.hit_tone,
            WaveToneSkin {
                chroma: 0.6,
                lightness: 0.88,
            }
        );
    }

    #[kithara::test]
    fn band_tones_keep_hue_and_take_the_lightness_and_chroma_of_the_rule() {
        let wave = builtin::skin_doc().wave;
        for (hex, in_gamut_hit) in [
            ("#d8456b", false),
            ("#ecc766", true),
            ("#68c4a0", true),
            ("#5aa9f2", false),
            ("#9b5de5", false),
        ] {
            let base_rgba = parse_rgba(hex);
            let base = srgb_to_oklch([base_rgba[0], base_rgba[1], base_rgba[2]]);
            let [shape_rgba, line_rgba, hit_rgba] =
                derive_band_tones(base_rgba, wave.shape_tone, wave.line_tone, wave.hit_tone);
            let shape = srgb_to_oklch([shape_rgba[0], shape_rgba[1], shape_rgba[2]]);
            let line = srgb_to_oklch([line_rgba[0], line_rgba[1], line_rgba[2]]);
            let hit = srgb_to_oklch([hit_rgba[0], hit_rgba[1], hit_rgba[2]]);

            assert_eq!(line_rgba, base_rgba);
            assert!(shape.l < line.l && line.l < hit.l);
            assert!((shape.l - base.l * 0.7).abs() < 1e-3);
            assert!((shape.c - base.c * 0.9).abs() < 1e-3);
            assert!((hit.l - 0.88).abs() < 1e-3);
            if in_gamut_hit {
                assert!((hit.c - base.c * 0.6).abs() < 1e-3);
            } else {
                assert!(hit.c > 0.0 && hit.c <= base.c * 0.6 + 1e-3);
            }
            let max_hue_err = 0.5 * PI / 180.0;
            assert!(hue_distance_rad(shape.h, base.h) < max_hue_err);
            assert!(hue_distance_rad(hit.h, base.h) < max_hue_err);
        }
    }

    #[kithara::test]
    fn recoloring_one_band_in_skin_doc_leaves_other_band_tones_unchanged() {
        let base_doc = builtin::skin_doc();
        let origin = SourceUri("recolored.kskin.ron".to_owned());
        let patch = r##"(
            schema: "kithara.skin",
            version: 1,
            id: "kithara-recolored",
            palette: (wave_low: "#3a86ff"),
        )"##;
        let doc = parse_skin_over(base_doc, patch, &origin).expect("patch parses");
        let tones_for = |hex: &str| {
            derive_band_tones(
                parse_rgba(hex),
                doc.wave.shape_tone,
                doc.wave.line_tone,
                doc.wave.hit_tone,
            )
        };
        assert_ne!(
            tones_for(&doc.palette.wave_low),
            tones_for(&base_doc.palette.wave_low)
        );
        assert_eq!(
            tones_for(&doc.palette.wave_mid),
            tones_for(&base_doc.palette.wave_mid)
        );
        assert_eq!(
            tones_for(&doc.palette.wave_high),
            tones_for(&base_doc.palette.wave_high)
        );
    }

    #[cfg(feature = "render")]
    mod render_tests {
        use std::f32::consts::PI;

        use kithara_test_utils::kithara;

        use super::{hue_distance_rad, srgb_to_oklch};
        use crate::{builtin, doc::skin::parse_skin_over, ids::SourceUri, render::Skin};

        #[kithara::test]
        fn every_shipped_skin_orders_band_tones_by_rising_lightness() {
            for skin in builtin::skins() {
                for band in [
                    skin.wave_tones.low,
                    skin.wave_tones.mid,
                    skin.wave_tones.low_mid,
                    skin.wave_tones.high_mid,
                    skin.wave_tones.high,
                ] {
                    let shape = srgb_to_oklch([band.shape.r, band.shape.g, band.shape.b]);
                    let line = srgb_to_oklch([band.line.r, band.line.g, band.line.b]);
                    let hit = srgb_to_oklch([band.hit.r, band.hit.g, band.hit.b]);
                    assert!(shape.l < line.l && line.l < hit.l, "{}", skin.id());
                }
            }
        }

        #[kithara::test]
        fn changing_one_band_colour_updates_only_that_bands_tones() {
            let base = builtin::skin();
            let origin = SourceUri("recolored.kskin.ron".to_owned());
            let patch = r##"(
                schema: "kithara.skin",
                version: 1,
                id: "kithara-recolored",
                palette: (wave_low: "#3a86ff"),
            )"##;
            let doc = parse_skin_over(builtin::skin_doc(), patch, &origin).expect("patch parses");
            let resolved = Skin::resolve(doc, builtin::text_doc(), &origin, &builtin::resolver())
                .expect("patched skin resolves");

            assert_ne!(resolved.wave_tones.low.shape, base.wave_tones.low.shape);
            assert_ne!(resolved.wave_tones.low.line, base.wave_tones.low.line);
            assert_ne!(resolved.wave_tones.low.hit, base.wave_tones.low.hit);
            let expected_hue = srgb_to_oklch([
                resolved.wave_tones.low.line.r,
                resolved.wave_tones.low.line.g,
                resolved.wave_tones.low.line.b,
            ])
            .h;
            for tone in [resolved.wave_tones.low.shape, resolved.wave_tones.low.hit] {
                let actual = srgb_to_oklch([tone.r, tone.g, tone.b]);
                assert!(hue_distance_rad(actual.h, expected_hue) < 0.5 * PI / 180.0);
            }
            assert_eq!(resolved.wave_tones.mid, base.wave_tones.mid);
            assert_eq!(resolved.wave_tones.low_mid, base.wave_tones.low_mid);
            assert_eq!(resolved.wave_tones.high_mid, base.wave_tones.high_mid);
            assert_eq!(resolved.wave_tones.high, base.wave_tones.high);
        }
    }

    #[kithara::test]
    fn strict_validation_rejects_out_of_range_wave_metrics() {
        let origin = SourceUri("invalid.kskin.ron".to_owned());
        for bad_wave in [
            "line_width: 0.0",
            "line_width: -0.2",
            "line_width: 1.2",
            "transient_rise: 0.0",
            "transient_rise: -0.1",
            "transient_rise: 1.1",
            "attack_lookback_ms: -1.0",
            "shape_tone: (lightness: 0.0, chroma: 0.9)",
            "shape_tone: (lightness: 1.0, chroma: 0.9)",
            "shape_tone: (lightness: 0.7, chroma: -0.1)",
            "line_tone: (lightness: 0.5, chroma: 1.0)",
            "hit_tone: (lightness: 0.0, chroma: 0.6)",
            "hit_tone: (lightness: 1.2, chroma: 0.6)",
            "hit_tone: (lightness: 0.88, chroma: -0.2)",
        ] {
            let patch =
                format!(r#"(schema: "kithara.skin", version: 1, id: "bad", wave: ({bad_wave}))"#);
            assert!(matches!(
                parse_skin_over(builtin::skin_doc(), &patch, &origin),
                Err(UiDocError::BadSkinMetric { .. })
            ));
            let override_patch = format!(
                r#"(schema: "kithara.skin", version: 1, id: "bad-override",
                    overrides: {{"deck/wave": (wave: ({bad_wave}))}})"#
            );
            assert!(matches!(
                parse_skin_over(builtin::skin_doc(), &override_patch, &origin),
                Err(UiDocError::BadSkinMetric { .. })
            ));
        }

        let dark = builtin::resolver()
            .load(None, builtin::DARK_SKIN_PATH)
            .expect("dark skin loads")
            .text
            .replacen("transient_rise: 0.2,", "transient_rise: 0.0,", 1);
        assert!(matches!(
            parse_skin(&dark, &origin),
            Err(UiDocError::BadSkinMetric { .. })
        ));
    }

    #[kithara::test]
    fn band_tones_normalize_semi_transparent_hex_colors_to_full_opacity() {
        let wave = builtin::skin_doc().wave;
        let opaque = derive_band_tones(
            parse_rgba("#d8456b"),
            wave.shape_tone,
            wave.line_tone,
            wave.hit_tone,
        );
        let semi_transparent = derive_band_tones(
            parse_rgba("#d8456b80"),
            wave.shape_tone,
            wave.line_tone,
            wave.hit_tone,
        );

        assert_eq!(semi_transparent, opaque);
        for tone in semi_transparent {
            assert!((tone[3] - 1.0).abs() < f32::EPSILON);
        }
    }

    #[kithara::test]
    fn strict_validation_rejects_light_band_color_above_hit_lightness() {
        let origin = SourceUri("light-band.kskin.ron".to_owned());
        let light_rgba = parse_rgba("#f5f5f5");
        assert!(srgb_to_oklch([light_rgba[0], light_rgba[1], light_rgba[2]]).l > 0.88);

        let invalid = r##"(
            schema: "kithara.skin",
            version: 1,
            id: "light-band-invalid",
            palette: (wave_low: "#f5f5f5"),
        )"##;
        assert!(matches!(
            parse_skin_over(builtin::skin_doc(), invalid, &origin),
            Err(UiDocError::BadSkinMetric {
                field: "wave.hit_tone.lightness",
                ..
            })
        ));

        let compatible = r##"(
            schema: "kithara.skin",
            version: 1,
            id: "light-band-compatible",
            palette: (wave_low: "#f5f5f5"),
            wave: (hit_tone: (lightness: 0.99, chroma: 0.6)),
        )"##;
        assert!(parse_skin_over(builtin::skin_doc(), compatible, &origin).is_ok());
    }
}
