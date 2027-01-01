use kithara_test_utils::kithara;
use num_traits::cast::AsPrimitive;

use super::{
    bars::{self, Played},
    face::{Drawn, Wave},
    layers::{self, OverviewWave, WindowBars},
    strips::rgba_bytes,
    zoom_math::{bar_grid, lookback_buckets, window_bounds},
};
use crate::{
    builtin,
    draw::{DrawCmd, DrawList, DrawListBuilder, Geom, Paint, Pt, Rect, Rgba, Verb},
    module::WaveStyle,
    render::{ReadValue, Reads, WaveBandTones, WaveBands, WaveBucket, WaveformView},
    shaping::TextContext,
    skin::WaveSkin,
};

fn distinct_tones() -> [WaveBandTones; 4] {
    [0.2_f32, 0.4, 0.6, 0.8].map(|r| {
        WaveBandTones::new(
            Rgba {
                r,
                a: 1.0,
                b: 0.1,
                g: 0.1,
            },
            Rgba {
                r,
                a: 1.0,
                b: 0.2,
                g: 0.5,
            },
            Rgba {
                r,
                a: 1.0,
                b: 0.3,
                g: 0.9,
            },
        )
    })
}

fn mono_low(level: u8) -> WaveBucket {
    WaveBucket {
        left: [level, 0, 0, 0],
        right: [level, 0, 0, 0],
    }
}

fn bounds_for_columns(columns: usize, metrics: WaveSkin) -> Rect {
    let cols_f: f32 = columns.as_();
    let content_w = (cols_f * bars::step(metrics) - metrics.bar_gap).max(metrics.bar_width);
    Rect {
        h: 514.0,
        w: (content_w + metrics.content_inset * 2.0).round(),
        x: 0.0,
        y: 0.0,
    }
}

fn draw_one_bucket_per_bar(buckets: &[WaveBucket], bands: WaveBands) -> DrawList {
    let metrics = builtin::skin().wave;
    let bounds = bounds_for_columns(buckets.len(), metrics);
    assert_eq!(bars::columns(bounds, metrics), buckets.len());
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        bounds,
        OverviewWave {
            buckets,
            bands,
            metrics,
            played: None,
            tones: distinct_tones(),
        },
    );
    list.finish()
}

fn rects_matching(list: &DrawList, mut pred: impl FnMut(Rgba) -> bool) -> Vec<(Rect, Rgba)> {
    list.commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint: Paint::Solid(color),
            } if pred(*color) => Some((*rect, *color)),
            _ => None,
        })
        .collect()
}

fn hit_rects(list: &DrawList, tones: &[WaveBandTones; 4]) -> Vec<(Rect, Rgba)> {
    rects_matching(list, |color| tones.iter().any(|band| band.hit == color))
}

fn peak_rects(list: &DrawList, tones: &[WaveBandTones; 4]) -> Vec<(Rect, Rgba)> {
    rects_matching(list, |color| tones.iter().any(|band| band.line == color))
}

fn shape_paths(list: &DrawList) -> Vec<(Vec<Pt>, Rgba)> {
    list.commands()
        .iter()
        .filter_map(|cmd| match cmd {
            DrawCmd::Fill {
                geom: Geom::Path(path),
                paint: Paint::Solid(color),
            } => {
                let pts = path
                    .verbs()
                    .iter()
                    .filter_map(|verb| match verb {
                        Verb::MoveTo(pt) | Verb::LineTo(pt) => Some(*pt),
                        _ => None,
                    })
                    .collect();
                Some((pts, *color))
            }
            _ => None,
        })
        .collect()
}

#[kithara::test]
fn layer_order_emits_all_shapes_then_all_peak_lines_then_all_hit_lines_at_full_opacity() {
    let metrics = builtin::skin().wave;
    let lookback = lookback_buckets(metrics.attack_lookback_ms);
    let pad = WaveBucket {
        left: [51, 77, 77, 25],
        right: [51, 77, 77, 25],
    };
    let mut buckets = vec![pad; lookback];
    buckets.push(WaveBucket {
        left: [230, 179, 179, 204],
        right: [230, 179, 179, 204],
    });
    buckets.push(WaveBucket {
        left: [128, 102, 102, 77],
        right: [128, 102, 102, 77],
    });

    let tones = distinct_tones();
    let bounds = bounds_for_columns(buckets.len(), metrics);
    let overlay = Rgba {
        a: 1.0,
        b: 0.05,
        g: 0.05,
        r: 0.05,
    };
    for played in [None, Some(Played::new(bounds.w * 0.5, 0.5, overlay))] {
        let mut list = DrawListBuilder::default();
        layers::draw_overview(
            &mut list,
            bounds,
            OverviewWave {
                metrics,
                played,
                tones,
                bands: WaveBands::Three,
                buckets: &buckets,
            },
        );
        let drawn = list.finish();
        let mut phase = 0_u8;
        let mut counts = [0_usize; 3];
        for cmd in drawn.commands() {
            let DrawCmd::Fill {
                geom,
                paint: Paint::Solid(color),
            } = cmd
            else {
                panic!("unexpected command: {cmd:?}");
            };
            assert!((color.a - 1.0).abs() < 1e-6);
            let matches_tone = |pick: fn(WaveBandTones) -> Rgba| {
                tones.iter().any(|&b| {
                    pick(b) == *color
                        || played.is_some_and(|p| p.composited_color(pick(b)) == *color)
                })
            };
            let current_phase = match geom {
                Geom::Path(_) if matches_tone(|b| b.shape) => 0,
                Geom::Rect(_) if matches_tone(|b| b.line) => 1,
                Geom::Rect(_) if matches_tone(|b| b.hit) => 2,
                _ => panic!("unexpected command geometry/tone pair: {geom:?} {color:?}"),
            };
            assert!(current_phase >= phase);
            phase = current_phase;
            counts[usize::from(current_phase)] += 1;
        }
        assert!(counts.into_iter().all(|c| c > 0));
    }
}

#[kithara::test]
fn column_stacks_tallest_band_before_shorter_bands_when_high_exceeds_low() {
    let tones = distinct_tones();
    let bucket = WaveBucket {
        left: [51, 102, 153, 230],
        right: [0; 4],
    };
    let three = shape_paths(&draw_one_bucket_per_bar(
        &[bucket, bucket],
        WaveBands::Three,
    ));
    assert_eq!(
        three.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
        vec![tones[2].shape, tones[1].shape, tones[0].shape]
    );
    let four = shape_paths(&draw_one_bucket_per_bar(&[bucket, bucket], WaveBands::Four));
    assert_eq!(
        four.iter().map(|(_, c)| *c).collect::<Vec<_>>(),
        vec![
            tones[3].shape,
            tones[2].shape,
            tones[1].shape,
            tones[0].shape
        ]
    );
}

#[kithara::test]
fn shape_height_is_five_bar_mean_and_sustained_tone_draws_no_hits() {
    let tones = distinct_tones();
    let impulse = [51_u8, 51, 179, 51, 51].map(mono_low);
    let drawn = draw_one_bucket_per_bar(&impulse, WaveBands::Three);
    let metrics = builtin::skin().wave;
    let mid_bar_center =
        metrics.content_inset + 2.0 * bars::step(metrics) + metrics.bar_width / 2.0;

    let at_mid = shape_paths(&drawn)
        .into_iter()
        .filter(|(_, color)| *color == tones[0].shape)
        .find_map(|(pts, _)| {
            pts.iter()
                .find(|pt| (pt.x - mid_bar_center).abs() < 1e-3 && pt.y < 257.0)
                .map(|pt| 257.0 - pt.y)
        })
        .expect("shape vertex at middle bar centre");
    let expected = (51.0 * 4.0 + 179.0) / 5.0;
    assert!((at_mid - expected).abs() < 0.05);

    let sustained = vec![mono_low(128); 16];
    let sustained_drawn = draw_one_bucket_per_bar(&sustained, WaveBands::Three);
    assert!(hit_rects(&sustained_drawn, &tones).is_empty());
    let upper_pts: Vec<Pt> = shape_paths(&sustained_drawn)
        .into_iter()
        .filter(|(_, color)| *color == tones[0].shape)
        .flat_map(|(pts, _)| pts)
        .filter(|pt| pt.y < 257.0)
        .collect();
    assert!(!upper_pts.is_empty());
    for pt in upper_pts {
        assert!(((257.0 - pt.y) - 128.0).abs() < 1e-3);
    }
}

#[kithara::test]
fn peak_lines_partition_into_non_overlapping_segments_with_skin_line_width() {
    let tones = distinct_tones();
    let bucket = WaveBucket {
        left: [51, 128, 128, 204],
        right: [0; 4],
    };
    let metrics = builtin::skin().wave;
    assert_eq!(metrics.bar_width, 3.0);
    assert!((metrics.line_width - 1.0 / 3.0).abs() < 1e-6);

    let segments = peak_rects(
        &draw_one_bucket_per_bar(&[bucket], WaveBands::Three),
        &tones,
    );
    assert_eq!(segments.len(), 3);
    let center_x = metrics.content_inset + metrics.bar_width / 2.0;
    for (rect, _) in &segments {
        assert!((rect.w - 1.0).abs() < 1e-5);
        assert!((rect.x + rect.w / 2.0 - center_x).abs() < 1e-5);
    }
    assert_eq!(segments[0].1, tones[0].line);
    assert!(
        (segments[0].0.y - (257.0 - 51.0)).abs() < 1e-4 && (segments[0].0.h - 51.0).abs() < 1e-4
    );
    assert_eq!(segments[1].1, tones[1].line);
    assert!(
        (segments[1].0.y - (257.0 - 128.0)).abs() < 1e-4 && (segments[1].0.h - 77.0).abs() < 1e-4
    );
    assert_eq!(segments[2].1, tones[2].line);
    assert!(
        (segments[2].0.y - (257.0 - 204.0)).abs() < 1e-4 && (segments[2].0.h - 76.0).abs() < 1e-4
    );
    assert!((segments[1].0.y + segments[1].0.h - segments[0].0.y).abs() < 1e-4);
    assert!((segments[2].0.y + segments[2].0.h - segments[1].0.y).abs() < 1e-4);

    let thin_metrics = WaveSkin {
        bar_width: 2.0,
        line_width: 0.2,
        ..metrics
    };
    let mut thin_list = DrawListBuilder::default();
    layers::draw_overview(
        &mut thin_list,
        Rect {
            h: 514.0,
            w: 12.0,
            x: 0.0,
            y: 0.0,
        },
        OverviewWave {
            tones,
            bands: WaveBands::Three,
            buckets: &[bucket],
            metrics: thin_metrics,
            played: None,
        },
    );
    for (rect, _) in peak_rects(&thin_list.finish(), &tones) {
        assert_eq!(rect.w, 1.0);
    }
}

#[kithara::test]
fn hit_after_silence_draws_hit_line_to_eighty_percent() {
    let tones = distinct_tones();
    let lookback = lookback_buckets(builtin::skin().wave.attack_lookback_ms);
    let mut buckets = vec![mono_low(0); lookback];
    buckets.push(mono_low(204));

    let hits = hit_rects(&draw_one_bucket_per_bar(&buckets, WaveBands::Three), &tones);
    assert_eq!(hits.len(), 2);
    let upper = hits.iter().find(|(r, _)| r.y < 257.0).expect("upper hit");
    let lower = hits.iter().find(|(r, _)| r.y >= 257.0).expect("lower hit");
    assert_eq!(upper.1, tones[0].hit);
    assert!((upper.0.h - 204.0).abs() < 1e-4 && (upper.0.y + upper.0.h - 257.0).abs() < 1e-4);
    assert_eq!(lower.1, tones[0].hit);
    assert!((lower.0.h - 204.0).abs() < 1e-4 && (lower.0.y - 257.0).abs() < 1e-4);
}

#[kithara::test]
fn hit_over_a_pad_draws_hit_line_to_ninety_percent() {
    let tones = distinct_tones();
    let lookback = lookback_buckets(builtin::skin().wave.attack_lookback_ms);
    let mut buckets = vec![mono_low(102); lookback];
    buckets.push(mono_low(230));

    let hits = hit_rects(&draw_one_bucket_per_bar(&buckets, WaveBands::Three), &tones);
    assert_eq!(hits.len(), 2);
    for (rect, color) in hits {
        assert_eq!(color, tones[0].hit);
        assert!((rect.h - 230.0).abs() < 1e-4 && (rect.w - 1.0).abs() < 1e-5);
    }

    let mut right_only = vec![
        WaveBucket {
            left: [0; 4],
            right: [102, 0, 0, 0],
        };
        lookback
    ];
    right_only.push(WaveBucket {
        left: [0; 4],
        right: [230, 0, 0, 0],
    });
    let right_hits = hit_rects(
        &draw_one_bucket_per_bar(&right_only, WaveBands::Three),
        &tones,
    );
    assert_eq!(right_hits.len(), 1);
    assert_eq!(right_hits[0].0.y, 257.0);
    assert!((right_hits[0].0.h - 230.0).abs() < 1e-4);
}

#[kithara::test]
fn slow_swell_and_decay_after_hit_draw_no_hit_lines() {
    let tones = distinct_tones();
    let swell: Vec<_> = (0_u8..20).map(|step| mono_low(step * 12)).collect();
    assert!(hit_rects(&draw_one_bucket_per_bar(&swell, WaveBands::Three), &tones).is_empty());

    let metrics = builtin::skin().wave;
    let lookback = lookback_buckets(metrics.attack_lookback_ms);
    let mut decay = vec![mono_low(0); lookback];
    decay.extend([230_u8, 200, 170, 140, 110, 80, 50, 20, 0].map(mono_low));
    let hits = hit_rects(&draw_one_bucket_per_bar(&decay, WaveBands::Three), &tones);
    let attack_x = metrics.content_inset
        + AsPrimitive::<f32>::as_(lookback) * bars::step(metrics)
        + metrics.bar_width / 2.0;
    assert_eq!(hits.len(), 2);
    for (rect, _) in hits {
        assert!((rect.x + rect.w / 2.0 - attack_x).abs() < 1e-4);
    }
}

#[kithara::test]
fn wide_bar_holding_one_height_throughout_has_no_hit_line() {
    let tones = distinct_tones();
    let metrics = builtin::skin().wave;
    let per_bar = lookback_buckets(metrics.attack_lookback_ms) + 20;
    let mut buckets = vec![mono_low(51); per_bar];
    buckets.extend(std::iter::repeat_n(mono_low(204), per_bar));

    let bounds = bounds_for_columns(2, metrics);
    assert_eq!(bars::columns(bounds, metrics), 2);
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        bounds,
        OverviewWave {
            metrics,
            tones,
            bands: WaveBands::Three,
            buckets: &buckets,
            played: None,
        },
    );
    assert!(hit_rects(&list.finish(), &tones).is_empty());
}

#[kithara::test]
fn wide_bar_varying_after_silence_draws_hit_line_to_its_peak() {
    let tones = distinct_tones();
    let metrics = builtin::skin().wave;
    let per_bar = lookback_buckets(metrics.attack_lookback_ms) + 20;
    let mut buckets = vec![mono_low(51); per_bar];
    buckets.extend((0..per_bar).map(|index| mono_low(u8::try_from(160 + index % 31).unwrap())));

    let bounds = bounds_for_columns(2, metrics);
    assert_eq!(bars::columns(bounds, metrics), 2);
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        bounds,
        OverviewWave {
            metrics,
            tones,
            bands: WaveBands::Three,
            buckets: &buckets,
            played: None,
        },
    );

    let hits = hit_rects(&list.finish(), &tones);
    assert_eq!(hits.len(), 2);
    for (rect, color) in hits {
        assert_eq!(color, tones[0].hit);
        assert!((rect.h - 190.0).abs() < 1e-4);
    }
}

#[kithara::test]
fn wide_bar_hits_only_the_band_that_varies_after_silence() {
    let tones = distinct_tones();
    let metrics = builtin::skin().wave;
    let per_bar = lookback_buckets(metrics.attack_lookback_ms) + 20;
    let silence = WaveBucket {
        left: [51, 51, 51, 51],
        right: [51, 51, 51, 51],
    };
    let mut buckets = vec![silence; per_bar];
    buckets.extend((0..per_bar).map(|index| {
        let varying = u8::try_from(160 + index % 31).unwrap();
        WaveBucket {
            left: [204, varying, 51, 51],
            right: [204, varying, 51, 51],
        }
    }));

    let bounds = bounds_for_columns(2, metrics);
    assert_eq!(bars::columns(bounds, metrics), 2);
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        bounds,
        OverviewWave {
            metrics,
            tones,
            bands: WaveBands::Three,
            buckets: &buckets,
            played: None,
        },
    );

    let hits = hit_rects(&list.finish(), &tones);
    assert_eq!(hits.len(), 2);
    for (rect, color) in hits {
        assert_eq!(color, tones[1].hit);
        assert!((rect.h - 190.0).abs() < 1e-4);
    }
}

#[kithara::test]
fn scrolling_by_whole_bars_preserves_shape_heights_peak_lines_and_hit_lines() {
    let tones = distinct_tones();
    let metrics = builtin::skin().wave;
    let step = bars::step(metrics);
    let bounds = Rect {
        h: 514.0,
        w: 160.0,
        x: 0.0,
        y: 0.0,
    };
    let zoom = 0.25_f32;
    let buckets: Vec<_> = (0_usize..320)
        .map(|idx| {
            if idx == 160 || idx == 184 {
                WaveBucket {
                    left: [240, 180, 180, 210],
                    right: [220, 160, 160, 190],
                }
            } else {
                let pad = u8::try_from(70 + (idx % 9) * 3).unwrap();
                WaveBucket {
                    left: [pad, pad + 20, pad + 20, pad / 2],
                    right: [pad, pad + 15, pad + 15, pad / 2],
                }
            }
        })
        .collect();

    let pos_a = 0.50_f32;
    let grid_a =
        bar_grid(bounds.w.round(), step, zoom, &window_bounds(pos_a, zoom)).expect("valid grid");
    let shift_bars = 4_i64;
    let pos_b = pos_a + AsPrimitive::<f32>::as_(shift_bars) * grid_a.norm_width;
    let dx = AsPrimitive::<f32>::as_(shift_bars) * step;

    let render_at = |position: f32| {
        let mut list = DrawListBuilder::default();
        layers::draw_window(
            &mut list,
            bounds,
            WindowBars {
                metrics,
                extent: [0., 1.],
                viewport: {
                    let window = window_bounds(position, zoom);
                    [window.start.into(), window.end.into()]
                },
                tones,
                bands: WaveBands::Three,
                buckets: &buckets,
                played: None,
            },
        );
        list.finish()
    };

    let drawn_a = render_at(pos_a);
    let drawn_b = render_at(pos_b);
    let (keep_min, keep_max) = (24.0_f32, bounds.w - 24.0);

    for (peaks_a, peaks_b) in [
        (peak_rects(&drawn_a, &tones), peak_rects(&drawn_b, &tones)),
        (hit_rects(&drawn_a, &tones), hit_rects(&drawn_b, &tones)),
    ] {
        let overlap: Vec<_> = peaks_b
            .iter()
            .filter(|(r, _)| r.x >= keep_min && r.x + r.w <= keep_max)
            .collect();
        assert!(!overlap.is_empty());
        for (rb, cb) in overlap {
            assert!(peaks_a.iter().any(|(ra, ca)| {
                ca == cb
                    && (ra.x - (rb.x + dx)).abs() < 1e-2
                    && (ra.y - rb.y).abs() < 1e-3
                    && (ra.h - rb.h).abs() < 1e-3
                    && (ra.w - rb.w).abs() < 1e-4
            }));
        }
    }

    let shapes_a = shape_paths(&drawn_a);
    let shapes_b = shape_paths(&drawn_b);
    let overlap_shapes: Vec<_> = shapes_b
        .iter()
        .filter(|(pts, _)| pts.iter().all(|pt| pt.x >= keep_min && pt.x <= keep_max))
        .collect();
    assert!(!overlap_shapes.is_empty());
    for (pts_b, cb) in overlap_shapes {
        assert!(shapes_a.iter().any(|(pts_a, ca)| {
            ca == cb
                && pts_a.len() == pts_b.len()
                && pts_a
                    .iter()
                    .zip(pts_b)
                    .all(|(pa, pb)| (pa.x - (pb.x + dx)).abs() < 1e-2 && (pa.y - pb.y).abs() < 1e-3)
        }));
    }
}

#[kithara::test]
fn stored_waveform_buckets_render_three_layers_in_overview_and_hero_without_reanalysis() {
    struct StoredReads<'wave>(&'wave [WaveBucket]);

    impl Reads for StoredReads<'_> {
        fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
            match endpoint.split_once('@').map_or(endpoint, |(id, _)| id) {
                "deck.playback.waveform" => Some(ReadValue::Waveform(WaveformView {
                    bands: WaveBands::Three,
                    beats: &[],
                    bpm: Some(124.0),
                    buckets: self.0,
                    cues: &[],
                    downbeats: &[],
                    r#loop: None,
                    revision: 42,
                    unready: &[],
                })),
                "deck.playback.position_normalized" => Some(ReadValue::Scalar(0.0)),
                _ => None,
            }
        }
    }

    let skin = builtin::skin();
    let lookback = lookback_buckets(skin.wave.attack_lookback_ms);
    let mut stored = vec![mono_low(90); lookback + 8];
    stored[lookback + 2] = mono_low(240);
    let reads = StoredReads(&stored);
    let value = reads.get("deck.playback.waveform").expect("waveform");
    let bounds = bounds_for_columns(stored.len(), skin.wave);
    let mut text = TextContext::from(skin.text_resources.as_ref());

    let overview_wave = Wave::new(WaveStyle::Default, skin);
    let overview_data = Drawn::read(WaveStyle::Default, 1.0, Some(&value), &reads, "@deck=a");
    let mut overview_list = DrawListBuilder::default();
    overview_wave.paint(&mut overview_list, &mut text, &overview_data, bounds, false);
    let overview_cmds = overview_list.finish();
    let low_tones = skin.wave_tones.low;
    assert!(!shape_paths(&overview_cmds).is_empty());
    assert!(!rects_matching(&overview_cmds, |c| c == low_tones.line).is_empty());
    assert!(!rects_matching(&overview_cmds, |c| c == low_tones.hit).is_empty());

    let hero_wave = Wave::new(WaveStyle::Hero, skin);
    let hero_data = Drawn::read(WaveStyle::Hero, 1.0, Some(&value), &reads, "@deck=a");
    let mut hero_list = DrawListBuilder::default();
    hero_wave.paint(&mut hero_list, &mut text, &hero_data, bounds, false);
    let hero_cmds = hero_list.finish();
    for expected in [low_tones.shape, low_tones.line, low_tones.hit] {
        let target = rgba_bytes(expected);
        assert!(hero_cmds.commands().iter().any(|cmd| matches!(
            cmd,
            DrawCmd::Clip { list, .. } if list.commands().iter().any(|nested| matches!(
                nested,
                DrawCmd::Image { image, .. }
                    if image.rgba().is_some_and(|px| px.as_chunks::<4>().0.contains(&target))
            ))
        )));
    }
}

#[kithara::test]
fn constant_signal_triggers_no_hits_with_tiny_transient_rise() {
    let tones = distinct_tones();
    let metrics = WaveSkin {
        transient_rise: 0.000_000_1,
        ..builtin::skin().wave
    };
    let sustained = vec![mono_low(128); 16];
    let bounds = bounds_for_columns(sustained.len(), metrics);
    let mut list = DrawListBuilder::default();
    layers::draw_overview(
        &mut list,
        bounds,
        OverviewWave {
            metrics,
            tones,
            bands: WaveBands::Three,
            buckets: &sustained,
            played: None,
        },
    );
    assert!(hit_rects(&list.finish(), &tones).is_empty());
}

#[kithara::test]
fn nan_progress_normalizes_to_zero_without_emitting_nan_geometry() {
    struct NanProgressReads<'wave>(&'wave [WaveBucket]);

    impl Reads for NanProgressReads<'_> {
        fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
            match endpoint.split_once('@').map_or(endpoint, |(id, _)| id) {
                "deck.playback.waveform" => Some(ReadValue::Waveform(WaveformView {
                    bands: WaveBands::Three,
                    beats: &[],
                    bpm: None,
                    buckets: self.0,
                    cues: &[],
                    downbeats: &[],
                    r#loop: None,
                    revision: 1,
                    unready: &[],
                })),
                "deck.playback.position_normalized" => Some(ReadValue::Scalar(f64::NAN)),
                _ => None,
            }
        }
    }

    let assert_all_finite = |list: &DrawList| {
        assert!(!list.commands().is_empty());
        for cmd in list.commands() {
            match cmd {
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    ..
                } => {
                    assert!(
                        rect.x.is_finite()
                            && rect.y.is_finite()
                            && rect.w.is_finite()
                            && rect.h.is_finite(),
                        "non-finite rect: {rect:?}"
                    );
                }
                DrawCmd::Fill {
                    geom: Geom::Path(path),
                    ..
                } => {
                    for verb in path.verbs() {
                        if let Verb::MoveTo(pt) | Verb::LineTo(pt) = verb {
                            assert!(
                                pt.x.is_finite() && pt.y.is_finite(),
                                "non-finite pt: {pt:?}"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    };

    let tones = distinct_tones();
    let metrics = builtin::skin().wave;
    let buckets = vec![mono_low(128); 8];
    let bounds = bounds_for_columns(buckets.len(), metrics);
    let overlay = Rgba {
        a: 1.0,
        b: 0.05,
        g: 0.05,
        r: 0.05,
    };
    let mut direct_list = DrawListBuilder::default();
    layers::draw_overview(
        &mut direct_list,
        bounds,
        OverviewWave {
            metrics,
            tones,
            bands: WaveBands::Three,
            buckets: &buckets,
            played: Some(Played::new(f32::NAN, 0.5, overlay)),
        },
    );
    assert_all_finite(&direct_list.finish());

    let skin = builtin::skin();
    let reads = NanProgressReads(&buckets);
    let value = reads.get("deck.playback.waveform").expect("waveform");
    let mut data = Drawn::read(WaveStyle::Default, 1.0, Some(&value), &reads, "@deck=a");
    assert_eq!(data.progress, 0.0);
    data.progress = f32::NAN;
    let wave = Wave::new(WaveStyle::Default, skin);
    let mut text = TextContext::from(skin.text_resources.as_ref());
    let mut list = DrawListBuilder::default();
    wave.paint(&mut list, &mut text, &data, bounds, false);
    assert_all_finite(&list.finish());
}

#[kithara::test]
fn wide_window_matches_overview_across_tile_boundaries() {
    let mut metrics = builtin::skin().wave;
    metrics.content_inset = 0.;
    metrics.bar_width = 2.;
    metrics.bar_gap = 0.;
    let buckets: Vec<_> = (0..1024)
        .map(|i| mono_low(if i % 7 == 0 { 220 } else { 40 }))
        .collect();
    let bounds = bounds_for_columns(buckets.len(), metrics);
    let tones = distinct_tones();
    let bands = WaveBands::Three;
    let mut whole = DrawListBuilder::default();
    let mut window = DrawListBuilder::default();
    layers::draw_overview(
        &mut whole,
        bounds,
        OverviewWave {
            metrics,
            buckets: &buckets,
            bands,
            tones,
            played: None,
        },
    );
    layers::draw_window(
        &mut window,
        bounds,
        WindowBars {
            metrics,
            buckets: &buckets,
            bands,
            tones,
            played: None,
            extent: [0., 1.],
            viewport: [0., 1.],
        },
    );
    let expected = whole.finish();
    let actual = window.finish();
    assert!(!expected.commands().is_empty());
    assert_eq!(actual.commands().len(), expected.commands().len());
    for (a, b) in actual.commands().iter().zip(expected.commands()) {
        assert_eq!(a, b);
    }
}
