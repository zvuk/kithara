use std::ops::Range;

use num_traits::cast::AsPrimitive;

use crate::render::{WaveBands, WaveBucket, Zoom};

pub(super) mod consts {
    pub(crate) const SMOOTH_RADIUS: usize = 2;
}

/// Folded peak and steady-level floor for one bar across active bands and stereo sides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FoldedBar {
    pub(super) floor: WaveBucket,
    pub(super) peak: WaveBucket,
}

/// Bars tile the track from its origin, so a bar's content never depends on
/// the playhead; the window only selects which bars are visible and where
/// they land on screen. This is what makes playback scroll instead of
/// resampling: bar heights stay constant while their pixel positions glide.
#[derive(Clone, Copy)]
pub(crate) struct BarGrid {
    pub(crate) norm_width: f32,
    pub(crate) first: i64,
    pub(crate) last: i64,
}

/// The grid of bars covering `window` across a box `width` pixels wide, one bar
/// to every `step` pixels.
///
/// The pitch comes from the skin rather than from dividing the box by a column
/// count. A count that does not divide the box evenly leaves each bar a
/// fraction of a pixel further along than the last, and once that fraction adds
/// up to one the gap after a bar doubles — a black stripe repeating across the
/// waveform at a regular interval.
pub(crate) fn bar_grid(
    width: f32,
    step: f32,
    zoom: impl Into<Zoom>,
    window: &Range<f32>,
) -> Option<BarGrid> {
    if width <= 0.0 || step <= 0.0 {
        return None;
    }
    let norm_width = f32::from(zoom.into()) * step / width;
    let first: i64 = (window.start / norm_width).floor().as_();
    let last: i64 = (window.end / norm_width).ceil().as_();
    Some(BarGrid {
        norm_width,
        first,
        last,
    })
}

pub(crate) fn bar_bucket_range(bar: i64, norm_width: f32, bucket_count: usize) -> Range<usize> {
    if bar < 0 || bucket_count == 0 || norm_width <= 0.0 {
        return 0..0;
    }
    let bucket_count_f: f64 = bucket_count.as_();
    let bar_f: f64 = bar.as_();
    let norm_width_f = f64::from(norm_width);
    let lo = (bar_f * norm_width_f * bucket_count_f).floor();
    let hi = ((bar_f + 1.0) * norm_width_f * bucket_count_f).floor();
    let hi = hi.max(lo + 1.0);
    let start = lo.clamp(0.0, bucket_count_f);
    let end = hi.clamp(0.0, bucket_count_f);
    if start >= end {
        return 0..0;
    }
    let start: usize = start.as_();
    let end: usize = end.as_();
    start..end
}

pub(super) const fn band_count(bands: WaveBands) -> usize {
    match bands {
        WaveBands::Three => 3,
        WaveBands::Four => 4,
    }
}

fn band_levels(side: [u8; 4], bands: WaveBands) -> [u8; 4] {
    match bands {
        WaveBands::Three => [side[0], side[1].max(side[2]), side[3], 0],
        WaveBands::Four => side,
    }
}

pub(super) fn lookback_buckets(lookback_ms: f32) -> usize {
    const BUCKET_MS: f32 = 64.0 / 44.1;

    if !lookback_ms.is_finite() || lookback_ms <= 0.0 {
        return 0;
    }
    (lookback_ms / BUCKET_MS).round().as_()
}

/// Folds one bar to its peak and to its steady level. Per band and side, the
/// steady level is the lowest height over the bar's buckets and the lookback
/// before them. In a bar wider than the lookback, a band that holds one height
/// throughout has held it for longer than the lookback, so its steady level is
/// that height and not whatever came before it.
pub(super) fn fold_bucket_range(
    buckets: &[WaveBucket],
    range: Range<usize>,
    lookback: usize,
    bands: WaveBands,
) -> Option<FoldedBar> {
    let bar_slice = buckets.get(range.clone())?;
    let first = bar_slice.first().copied()?;
    let map_bucket = |bucket: WaveBucket| WaveBucket {
        left: band_levels(bucket.left, bands),
        right: band_levels(bucket.right, bands),
    };
    let first = map_bucket(first);
    let (peak, low) = bar_slice
        .iter()
        .copied()
        .skip(1)
        .fold((first, first), |(peak, low), raw| {
            let mapped = map_bucket(raw);
            (
                WaveBucket {
                    left: std::array::from_fn(|i| peak.left[i].max(mapped.left[i])),
                    right: std::array::from_fn(|i| peak.right[i].max(mapped.right[i])),
                },
                WaveBucket {
                    left: std::array::from_fn(|i| low.left[i].min(mapped.left[i])),
                    right: std::array::from_fn(|i| low.right[i].min(mapped.right[i])),
                },
            )
        });
    let recent = buckets
        .get(range.start.saturating_sub(lookback)..range.start)?
        .iter()
        .copied()
        .fold(low, |low, raw| {
            let mapped = map_bucket(raw);
            WaveBucket {
                left: std::array::from_fn(|i| low.left[i].min(mapped.left[i])),
                right: std::array::from_fn(|i| low.right[i].min(mapped.right[i])),
            }
        });
    let wider_than_lookback = range.end.saturating_sub(range.start) > lookback;
    let steady = |held: u8, top: u8, recent: u8| {
        if wider_than_lookback && held == top {
            top
        } else {
            recent
        }
    };
    let floor = WaveBucket {
        left: std::array::from_fn(|i| steady(low.left[i], peak.left[i], recent.left[i])),
        right: std::array::from_fn(|i| steady(low.right[i], peak.right[i], recent.right[i])),
    };
    Some(FoldedBar { floor, peak })
}

#[cfg(test)]
pub(crate) fn max_bucket(buckets: &[WaveBucket], range: Range<usize>) -> Option<WaveBucket> {
    let mut buckets = buckets.get(range)?.iter().copied();
    let first = buckets.next()?;
    Some(buckets.fold(first, |peak, bucket| WaveBucket {
        left: std::array::from_fn(|i| peak.left[i].max(bucket.left[i])),
        right: std::array::from_fn(|i| peak.right[i].max(bucket.right[i])),
    }))
}

pub(crate) fn norm_to_x(norm: f32, window: &Range<f32>, width: f32) -> f32 {
    let span = f64::from(window.end) - f64::from(window.start);
    if span <= 0.0 {
        return 0.0;
    }
    ((f64::from(norm) - f64::from(window.start)) / span * f64::from(width)).as_()
}

pub(crate) fn visible_marks<'a>(marks: &'a [f32], window: &Range<f32>) -> &'a [f32] {
    marks
        .get(visible_mark_range(marks, window))
        .unwrap_or_default()
}

pub(crate) fn visible_mark_range(marks: &[f32], window: &Range<f32>) -> Range<usize> {
    let start = marks.partition_point(|mark| *mark < window.start.max(0.0));
    let end = marks.partition_point(|mark| *mark <= window.end.min(1.0));
    start..end
}

pub(crate) fn window_bounds(position: f32, zoom: impl Into<Zoom>) -> Range<f32> {
    let position = if position.is_finite() {
        position.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let half_zoom = f32::from(zoom.into()) / 2.0;
    position - half_zoom..position + half_zoom
}

pub(crate) fn zoom_for_wheel(zoom: impl Into<Zoom>, delta_y: f32) -> Zoom {
    let zoom = zoom.into();
    let factor = if delta_y > 0.0 { 1.25 } else { 0.8 };
    Zoom::from(f32::from(zoom) * factor)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::render::DEFAULT_ZOOM;

    mod consts {
        pub(super) const EPSILON: f32 = 0.000_1;
    }

    fn assert_near(actual: impl Into<f32>, expected: f32) {
        let actual = actual.into();
        assert!(
            (actual - expected).abs() < consts::EPSILON,
            "expected {expected}, got {actual}"
        );
    }

    #[kithara::test]
    fn window_stays_centered_beyond_track_edges() {
        let start = window_bounds(0.01, DEFAULT_ZOOM);
        let end = window_bounds(0.99, DEFAULT_ZOOM);

        assert_near(start.start, -0.05);
        assert_near(start.end, 0.07);
        assert_near(end.start, 0.93);
        assert_near(end.end, 1.05);
    }

    #[kithara::test]
    fn zoom_and_position_are_clamped_before_windowing() {
        let narrow = window_bounds(-1.0, 0.0);
        let wide = window_bounds(2.0, 2.0);

        assert_near(narrow.start, -f32::from(Zoom::MIN) / 2.0);
        assert_near(narrow.end, f32::from(Zoom::MIN) / 2.0);
        assert_near(wide.start, 1.0 - f32::from(Zoom::MAX) / 2.0);
        assert_near(wide.end, 1.0 + f32::from(Zoom::MAX) / 2.0);
    }

    #[kithara::test]
    fn bar_content_is_anchored_to_the_track_not_the_window() {
        let near_start = bar_grid(40.0, 4.0, 0.25, &window_bounds(0.2, 0.25)).unwrap();
        let near_end = bar_grid(40.0, 4.0, 0.25, &window_bounds(0.9, 0.25)).unwrap();

        assert_eq!(near_start.norm_width, near_end.norm_width);
        for bar in near_start.first.max(0)..near_start.last {
            assert_eq!(
                bar_bucket_range(bar, near_start.norm_width, 128),
                bar_bucket_range(bar, near_end.norm_width, 128),
                "bar {bar}"
            );
        }
    }

    #[kithara::test]
    fn bar_grid_covers_the_window_and_only_the_window() {
        let window = window_bounds(0.5, 0.25);
        let grid = bar_grid(40.0, 4.0, 0.25, &window).unwrap();

        assert_near(grid.norm_width, 0.025);
        let first: f32 = grid.first.as_();
        let last: f32 = grid.last.as_();
        assert!(first * grid.norm_width <= window.start + consts::EPSILON);
        assert!(last * grid.norm_width >= window.end - consts::EPSILON);
        assert!((first + 1.0) * grid.norm_width > window.start);
        assert!((last - 1.0) * grid.norm_width < window.end);
        assert!(bar_grid(0.0, 4.0, 0.25, &window).is_none());
    }

    #[kithara::test]
    fn downsampled_bars_partition_the_track_without_overlap() {
        let norm_width = 0.025;
        let mut previous_end = None;
        for bar in 0..40 {
            let range = bar_bucket_range(bar, norm_width, 128);
            assert!(range.end > range.start, "bar {bar} is empty");
            if let Some(previous) = previous_end {
                assert_eq!(range.start, previous, "bar {bar} overlaps");
            }
            previous_end = Some(range.end);
        }
        assert_eq!(previous_end, Some(128));
    }

    #[kithara::test]
    fn off_track_bars_map_to_empty_bucket_ranges() {
        assert_eq!(bar_bucket_range(-3, 0.025, 128), 0..0);
        assert_eq!(bar_bucket_range(41, 0.025, 128), 0..0);
        assert_eq!(bar_bucket_range(2, 0.025, 0), 0..0);
    }

    #[kithara::test]
    fn resampling_takes_each_bands_maximum() {
        let buckets = [
            WaveBucket {
                left: [51, 204, 204, 77],
                right: [51, 204, 204, 77],
            },
            WaveBucket {
                left: [230, 102, 102, 179],
                right: [230, 102, 102, 179],
            },
        ];

        assert_eq!(
            max_bucket(&buckets, 0..2),
            Some(WaveBucket {
                left: [230, 204, 204, 179],
                right: [230, 204, 204, 179]
            })
        );
        assert_eq!(max_bucket(&buckets, 1..1), None);
    }

    #[kithara::test]
    fn normalized_positions_map_through_the_zoom_window() {
        let window = window_bounds(0.5, 0.2);

        assert_near(norm_to_x(0.4, &window, 200.0), 0.0);
        assert_near(norm_to_x(0.5, &window, 200.0), 100.0);
        assert_near(norm_to_x(0.6, &window, 200.0), 200.0);
    }

    #[kithara::test]
    fn visible_marks_exclude_the_rest_of_the_track() {
        let marks = [0.1, 0.25, 0.3, 0.35, 0.9];
        let window = 0.2..0.4;

        assert_eq!(visible_mark_range(&marks, &window), 1..4);
        assert_eq!(visible_marks(&marks, &window), &[0.25, 0.3, 0.35]);
    }

    #[kithara::test]
    fn wheel_uses_canonical_factors_and_clamps() {
        assert_near(zoom_for_wheel(0.12, 1.0), 0.15);
        assert_near(zoom_for_wheel(0.12, -1.0), 0.096);
        assert_near(
            zoom_for_wheel(f32::from(Zoom::MAX), 1.0),
            f32::from(Zoom::MAX),
        );
        assert_near(
            zoom_for_wheel(f32::from(Zoom::MIN), -1.0),
            f32::from(Zoom::MIN),
        );
    }

    #[kithara::test]
    fn fold_takes_bar_maximum_and_lookback_minimum_per_band_and_side() {
        let lookback = lookback_buckets(60.0);
        assert_eq!(lookback, 41);

        let mut buckets = vec![
            WaveBucket {
                left: [102, 150, 0, 51],
                right: [77, 0, 120, 25],
            };
            lookback
        ];
        buckets.push(WaveBucket {
            left: [230, 0, 150, 204],
            right: [77, 120, 0, 25],
        });

        let four = fold_bucket_range(&buckets, lookback..lookback + 1, lookback, WaveBands::Four)
            .expect("folded four-band bar");
        assert_eq!(four.peak.left, [230, 0, 150, 204]);
        assert_eq!(four.floor.left, [102, 0, 0, 51]);
        assert_eq!(four.peak.right, [77, 120, 0, 25]);
        assert_eq!(four.floor.right, [77, 0, 0, 25]);

        let three = fold_bucket_range(&buckets, lookback..lookback + 1, lookback, WaveBands::Three)
            .expect("folded three-band bar");
        assert_eq!(three.peak.left, [230, 150, 204, 0]);
        assert_eq!(three.floor.left, [102, 150, 51, 0]);
        assert_eq!(three.peak.right, [77, 120, 25, 0]);
        assert_eq!(three.floor.right, [77, 120, 25, 0]);
    }

    #[kithara::test]
    fn wide_bar_holding_one_height_throughout_has_floor_equal_to_peak() {
        let lookback = lookback_buckets(60.0);
        let span = lookback + 20;
        let mut buckets = vec![
            WaveBucket {
                left: [51, 51, 51, 51],
                right: [51, 51, 51, 51],
            };
            span
        ];
        buckets.extend(std::iter::repeat_n(
            WaveBucket {
                left: [204, 204, 204, 204],
                right: [204, 204, 204, 204],
            },
            span,
        ));

        let folded = fold_bucket_range(&buckets, span..span * 2, lookback, WaveBands::Four)
            .expect("wide bar folds");
        assert_eq!(folded.peak.left, [204, 204, 204, 204]);
        assert_eq!(folded.floor.left, [204, 204, 204, 204]);
    }

    #[kithara::test]
    fn wide_bar_varying_after_silence_takes_the_silence_as_its_floor() {
        let lookback = lookback_buckets(60.0);
        let span = lookback + 20;
        let mut buckets = vec![
            WaveBucket {
                left: [51, 51, 51, 51],
                right: [51, 51, 51, 51],
            };
            span
        ];
        buckets.extend((0..span).map(|index| {
            let level = u8::try_from(160 + index % 31).unwrap();
            WaveBucket {
                left: [level; 4],
                right: [level; 4],
            }
        }));

        let folded = fold_bucket_range(&buckets, span..span * 2, lookback, WaveBands::Four)
            .expect("wide bar folds");
        assert_eq!(folded.peak.left, [190, 190, 190, 190]);
        assert_eq!(folded.floor.left, [51, 51, 51, 51]);
        assert_eq!(folded.floor.right, [51, 51, 51, 51]);
    }

    #[kithara::test]
    fn wide_bar_judges_each_band_and_side_on_its_own() {
        let lookback = lookback_buckets(60.0);
        let span = lookback + 20;
        let mut buckets = vec![
            WaveBucket {
                left: [51, 51, 51, 51],
                right: [51, 51, 51, 51],
            };
            span
        ];
        buckets.extend((0..span).map(|index| {
            let varying = u8::try_from(160 + index % 31).unwrap();
            WaveBucket {
                left: [204, varying, 204, varying],
                right: [varying, 204, varying, 204],
            }
        }));

        let folded = fold_bucket_range(&buckets, span..span * 2, lookback, WaveBands::Four)
            .expect("wide bar folds");
        assert_eq!(folded.peak.left, [204, 190, 204, 190]);
        assert_eq!(folded.floor.left, [204, 51, 204, 51]);
        assert_eq!(folded.peak.right, [190, 204, 190, 204]);
        assert_eq!(folded.floor.right, [51, 204, 51, 204]);
    }

    #[kithara::test]
    fn intermediate_width_bar_keeps_full_lookback_window_before_bar_start() {
        let lookback = lookback_buckets(60.0);
        assert_eq!(lookback, 41);
        let bar_width = 20;
        let bar_start = lookback;
        let mut buckets = vec![
            WaveBucket {
                left: [150, 150, 150, 150],
                right: [150, 150, 150, 150],
            };
            bar_start + bar_width
        ];
        // 35 buckets before bar_start: inside the 41-bucket lookback, outside a shrunk 22-bucket trail.
        buckets[bar_start - 35] = WaveBucket {
            left: [51, 51, 51, 51],
            right: [51, 51, 51, 51],
        };
        for bucket in &mut buckets[bar_start..bar_start + bar_width] {
            *bucket = WaveBucket {
                left: [204, 204, 204, 204],
                right: [204, 204, 204, 204],
            };
        }

        let folded = fold_bucket_range(
            &buckets,
            bar_start..bar_start + bar_width,
            lookback,
            WaveBands::Four,
        )
        .expect("intermediate-width bar folds");
        assert_eq!(folded.peak.left, [204, 204, 204, 204]);
        assert_eq!(folded.floor.left, [51, 51, 51, 51]);
        assert_eq!(folded.floor.right, [51, 51, 51, 51]);
    }
}
