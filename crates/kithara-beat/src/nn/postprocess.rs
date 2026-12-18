use kithara_dsp::window::centred_maxima;
use num_traits::cast::AsPrimitive;

use crate::{
    mark::BeatMark,
    nn::{api::BeatError, config::BeatConfig, consts},
};

pub(crate) fn decode(
    beat_logits: &[f32],
    downbeat_logits: &[f32],
    config: &BeatConfig,
) -> Result<(Vec<BeatMark>, Vec<BeatMark>), BeatError> {
    if beat_logits.len() != downbeat_logits.len() {
        return Err(BeatError::Inference {
            reason: format!(
                "beat_logits length ({}) != downbeat_logits length ({})",
                beat_logits.len(),
                downbeat_logits.len()
            ),
        });
    }

    let beats = find_marks(beat_logits, config);
    let mut downbeats = find_marks(downbeat_logits, config);

    snap_downbeats_to_beats(&beats, &mut downbeats);

    Ok((beats, downbeats))
}

#[derive(Clone, Copy, Debug)]
struct Peak {
    logit: f32,
    at: f64,
}

impl Peak {
    fn mark(self) -> BeatMark {
        BeatMark {
            at: (self.at / f64::from(consts::FPS)).as_(),
            confidence: sigmoid(self.logit),
        }
    }
}

fn sigmoid(logit: f32) -> f32 {
    1.0 / (1.0 + (-logit).exp())
}

/// Logits whose neighbourhood maxima one scratch pass covers.
const MAXIMA_SCRATCH: usize = 256;

/// A candidate beats the threshold and no neighbour is greater. The maxima
/// are never `NaN`, and `logit > threshold` already rejects a `NaN` logit,
/// so `largest <= logit` is exactly `!(largest > logit)`.
fn candidates<'a>(
    logits: &'a [f32],
    config: &'a BeatConfig,
) -> impl Iterator<Item = (usize, f32)> + 'a {
    (0..logits.len())
        .step_by(MAXIMA_SCRATCH)
        .flat_map(move |first| {
            let mut maxima = [0.0_f32; MAXIMA_SCRATCH];
            let count = centred_maxima(logits, config.peak_half_width, first, &mut maxima);
            maxima
                .into_iter()
                .take(count)
                .zip(logits.iter().skip(first).copied())
                .enumerate()
                .filter_map(move |(offset, (largest, logit))| {
                    (logit > config.peak_threshold && largest <= logit)
                        .then_some((first + offset, logit))
                })
        })
}

fn visit_deduplicated_peaks(
    mut peaks: impl Iterator<Item = (usize, f32)>,
    width: usize,
    mut visit: impl FnMut(Peak),
) {
    let Some((first, first_logit)) = peaks.next() else {
        return;
    };

    let mut p: f64 = first.as_();
    let mut logit = first_logit;
    let mut c = 1.0_f64;

    for (p2_usize, p2_logit) in peaks {
        let p2: f64 = p2_usize.as_();
        if p2 - p <= width.as_() {
            c += 1.0;
            p += (p2 - p) / c;
            logit = logit.max(p2_logit);
        } else {
            visit(Peak { logit, at: p });
            p = p2;
            logit = p2_logit;
            c = 1.0;
        }
    }
    visit(Peak { logit, at: p });
}

fn find_marks(logits: &[f32], config: &BeatConfig) -> Vec<BeatMark> {
    let mut marks: Vec<BeatMark> = Vec::new();
    visit_deduplicated_peaks(candidates(logits, config), config.dedup_width, |peak| {
        marks.push(peak.mark());
    });
    marks
}

#[cfg(test)]
fn find_peaks(logits: &[f32], config: &BeatConfig) -> Vec<Peak> {
    let mut peaks: Vec<Peak> = Vec::new();
    visit_deduplicated_peaks(candidates(logits, config), config.dedup_width, |peak| {
        peaks.push(peak);
    });
    peaks
}

#[cfg(test)]
fn deduplicate_peaks(peaks: &[(usize, f32)], width: usize) -> Vec<Peak> {
    let mut deduplicated: Vec<Peak> = Vec::new();
    visit_deduplicated_peaks(peaks.iter().copied(), width, |peak| {
        deduplicated.push(peak);
    });
    deduplicated
}

fn snap_downbeats_to_beats(beats: &[BeatMark], downbeats: &mut Vec<BeatMark>) {
    if beats.is_empty() || downbeats.is_empty() {
        return;
    }

    for down in downbeats.iter_mut() {
        let pos = beats.partition_point(|beat| beat.at < down.at);

        let best = match (pos.checked_sub(1), beats.get(pos)) {
            (Some(before), Some(after)) => {
                if (down.at - beats[before].at).abs() <= (after.at - down.at).abs() {
                    beats[before].at
                } else {
                    after.at
                }
            }
            (Some(before), None) => beats[before].at,
            (None, Some(after)) => after.at,
            (None, None) => continue,
        };

        down.at = best;
    }

    downbeats.sort_by(|a, b| a.at.total_cmp(&b.at));
    downbeats.dedup_by(|dropped, kept| {
        if dropped.at != kept.at {
            return false;
        }
        kept.confidence = kept.confidence.max(dropped.confidence);
        true
    });
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn at(peaks: &[Peak]) -> Vec<f64> {
        peaks.iter().map(|peak| peak.at).collect()
    }

    fn seconds(marks: &[BeatMark]) -> Vec<f32> {
        marks.iter().map(|mark| mark.at).collect()
    }

    fn flat(len: usize) -> Vec<f32> {
        vec![-5.0; len]
    }

    fn marks(at: &[f32]) -> Vec<BeatMark> {
        at.iter()
            .map(|&at| BeatMark {
                at,
                confidence: 0.5,
            })
            .collect()
    }

    #[kithara::test(native)]
    fn a_stronger_peak_comes_back_more_confident() {
        let mut logits = flat(200);
        logits[50] = 0.5;
        logits[150] = 3.0;

        let (beats, _) = decode(&logits, &flat(200), &BeatConfig::default())
            .expect("equal-length logits decode");

        assert_eq!(beats.len(), 2, "both peaks clear the threshold");
        assert!(
            beats[0].confidence < beats[1].confidence,
            "the stronger logit is the more confident mark: {beats:?}"
        );
        for beat in &beats {
            assert!(
                beat.confidence > 0.0 && beat.confidence < 1.0,
                "a probability is never a certainty: {beat:?}"
            );
        }
    }

    #[kithara::test(native)]
    fn the_default_threshold_is_an_even_chance() {
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-6);
        assert!(sigmoid(-4.0) < 0.02);
        assert!(sigmoid(4.0) > 0.98);
    }

    #[kithara::test(native)]
    fn merged_peaks_keep_their_strongest_evidence() {
        let merged = deduplicate_peaks(&[(10, 0.5), (11, 2.0)], 1);

        assert_eq!(merged.len(), 1, "the two frames are one beat");
        assert_eq!(merged[0].at, 10.5);
        assert_eq!(merged[0].logit, 2.0);
    }

    #[kithara::test(native)]
    fn a_raised_threshold_drops_a_weak_peak() {
        let logits = [0.0, 0.0, 0.5, 1.0, 0.5, 0.0, 0.0];
        let strict = BeatConfig::builder().peak_threshold(1.5).build();

        assert_eq!(at(&find_peaks(&logits, &BeatConfig::default())), vec![3.0]);
        assert!(find_peaks(&logits, &strict).is_empty());
    }

    #[kithara::test(native)]
    fn a_wider_window_suppresses_a_neighbour_the_default_keeps() {
        let mut logits = vec![0.0; 10];
        logits[2] = 2.0;
        logits[6] = 1.0;
        let wide = BeatConfig::builder().peak_half_width(4).build();

        assert_eq!(
            at(&find_peaks(&logits, &BeatConfig::default())),
            vec![2.0, 6.0]
        );
        assert_eq!(at(&find_peaks(&logits, &wide)), vec![2.0]);
    }

    #[kithara::test(native)]
    fn a_wider_dedup_merges_peaks_the_default_reports_apart() {
        let peaks = [(10, 1.0), (14, 1.0)];

        assert_eq!(at(&deduplicate_peaks(&peaks, 1)), vec![10.0, 14.0]);
        assert_eq!(at(&deduplicate_peaks(&peaks, 4)), vec![12.0]);
    }

    #[kithara::test(native)]
    fn find_peaks_single_peak() {
        let logits = [0.0, 0.0, 0.5, 1.0, 0.5, 0.0, 0.0];
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert_eq!(at(&peaks), vec![3.0]);
    }

    #[kithara::test(native)]
    fn find_peaks_below_threshold() {
        let logits = [-1.0, -0.5, -2.0, -0.1];
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert!(peaks.is_empty());
    }

    #[kithara::test(native)]
    fn find_peaks_multiple_peaks() {
        let mut logits = vec![0.0; 20];
        logits[3] = 2.0;
        logits[15] = 1.5;
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert_eq!(at(&peaks), vec![3.0, 15.0]);
    }

    #[kithara::test(native)]
    fn find_peaks_window_suppresses_smaller_neighbour() {
        let mut logits = vec![0.0; 10];
        logits[4] = 2.0;
        logits[7] = 1.0;
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert_eq!(at(&peaks), vec![4.0]);
    }

    #[kithara::test(native)]
    fn find_peaks_outside_window_both_survive() {
        let mut logits = vec![0.0; 10];
        logits[2] = 2.0;
        logits[6] = 1.0;
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert_eq!(at(&peaks), vec![2.0, 6.0]);
    }

    #[kithara::test(native)]
    fn find_peaks_plateau_collapses_to_centre() {
        let logits = [0.0, 1.0, 1.0, 0.0];
        let peaks = find_peaks(&logits, &BeatConfig::default());
        assert_eq!(peaks.len(), 1);
        assert_eq!(peaks[0].at, 1.5);
    }

    #[kithara::test(native)]
    fn deduplicate_peaks_empty() {
        let peaks = deduplicate_peaks(&[], 1);
        assert!(peaks.is_empty());
    }

    #[kithara::test(native)]
    fn deduplicate_peaks_no_adjacent() {
        let peaks = deduplicate_peaks(&[(5, 1.0), (10, 1.0), (20, 1.0)], 1);
        assert_eq!(at(&peaks), vec![5.0, 10.0, 20.0]);
    }

    #[kithara::test(native)]
    fn deduplicate_peaks_merge() {
        let peaks = deduplicate_peaks(&[(10, 1.0), (11, 1.0), (12, 1.0), (20, 1.0)], 1);
        assert_eq!(at(&peaks), vec![10.5, 12.0, 20.0]);

        let peaks = deduplicate_peaks(&[(10, 1.0), (11, 1.0), (11, 1.0), (20, 1.0)], 1);
        assert_eq!(peaks.len(), 2);
        assert!((peaks[0].at - 32.0 / 3.0).abs() < 1e-9);
        assert_eq!(peaks[1].at, 20.0);
    }

    #[kithara::test(native)]
    fn deduplicate_peaks_single() {
        let peaks = deduplicate_peaks(&[(42, 1.0)], 1);
        assert_eq!(at(&peaks), vec![42.0]);
    }

    #[kithara::test(native)]
    fn snap_downbeats() {
        let beats = marks(&[1.0, 2.0, 3.0]);
        let mut downbeats = marks(&[1.1, 2.8]);
        snap_downbeats_to_beats(&beats, &mut downbeats);
        assert_eq!(seconds(&downbeats), vec![1.0, 3.0]);
    }

    #[kithara::test(native)]
    fn snap_downbeats_dedup() {
        let beats = marks(&[1.0, 2.0, 3.0]);
        let mut downbeats = vec![
            BeatMark {
                at: 1.8,
                confidence: 0.6,
            },
            BeatMark {
                at: 2.1,
                confidence: 0.9,
            },
        ];
        snap_downbeats_to_beats(&beats, &mut downbeats);
        assert_eq!(seconds(&downbeats), vec![2.0]);
        assert_eq!(downbeats[0].confidence, 0.9);
    }

    #[kithara::test(native)]
    fn snap_downbeats_empty_beats() {
        let beats: Vec<BeatMark> = vec![];
        let mut downbeats = marks(&[1.0, 2.0]);
        snap_downbeats_to_beats(&beats, &mut downbeats);
        assert_eq!(seconds(&downbeats), vec![1.0, 2.0]);
    }

    #[kithara::test(native)]
    fn snap_downbeats_empty_downbeats() {
        let beats = marks(&[1.0, 2.0]);
        let mut downbeats: Vec<BeatMark> = vec![];
        snap_downbeats_to_beats(&beats, &mut downbeats);
        assert!(downbeats.is_empty());
    }

    #[kithara::test(native)]
    fn decode_full() {
        let mut beat_logits = vec![-5.0; 200];
        let mut downbeat_logits = vec![-5.0; 200];

        beat_logits[50] = 3.0;
        beat_logits[100] = 2.5;
        beat_logits[150] = 4.0;
        downbeat_logits[51] = 2.0;

        let (beats, downbeats) =
            decode(&beat_logits, &downbeat_logits, &BeatConfig::default()).unwrap();

        assert_eq!(seconds(&beats), vec![1.0, 2.0, 3.0]);
        assert_eq!(seconds(&downbeats), vec![1.0]);
    }

    #[kithara::test(native)]
    fn decode_empty_logits() {
        let (beats, downbeats) = decode(&[], &[], &BeatConfig::default()).unwrap();
        assert!(beats.is_empty());
        assert!(downbeats.is_empty());
    }

    #[kithara::test(native)]
    fn decode_mismatched_lengths() {
        let err = decode(&[1.0, 2.0], &[1.0], &BeatConfig::default());
        assert!(err.is_err());
    }

    #[kithara::test(native)]
    fn a_plateau_across_the_scratch_chunk_boundary_dedups_to_its_centre() {
        let mut logits = flat(600);
        logits[255] = 2.0;
        logits[256] = 2.0;

        let peaks = find_peaks(&logits, &BeatConfig::default());

        assert_eq!(
            peaks.len(),
            1,
            "the plateau merges into one peak: {peaks:?}"
        );
        assert_eq!(at(&peaks), [255.5]);
        assert_eq!(peaks[0].logit, 2.0);
        assert_eq!(peaks[0].mark().confidence, sigmoid(2.0));
    }

    #[kithara::test(native)]
    fn a_stronger_neighbour_in_the_next_scratch_chunk_suppresses_the_candidate() {
        let mut logits = flat(600);
        logits[255] = 2.0;
        logits[256] = 3.0;

        let peaks = find_peaks(&logits, &BeatConfig::default());

        assert_eq!(at(&peaks), [256.0]);
        assert_eq!(peaks[0].mark().confidence, sigmoid(3.0));
    }
}
