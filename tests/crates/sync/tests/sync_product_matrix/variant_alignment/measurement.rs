use kithara_integration_tests::kithara;
use kithara_test_fixtures::variant_input::{
    TWO_DECK_ALIGNMENT_SAMPLE_RATE, two_deck_alignment_signal,
};
use rustfft::{FftPlanner, num_complex::Complex};

/// One output frame is the shared limit for every codec and event window.
pub(super) const ALIGNMENT_FRAMES: usize = 1;
const SEARCH_FRAMES: usize = 8_192;
const BEAT_FRAMES: usize = 24_000;
const BLOCK_FRAMES: usize = 65_536;
const MIN_FRAMES: usize = 8;
const MIN_CORRELATION: f64 = 0.5;
const MIN_PEAK_GAP: f64 = 0.000_1;

/// Signed lag of `right` against `left`, in frames.
#[derive(Debug)]
pub(super) struct Offset {
    /// Positive means the second capture is late.
    pub(super) frames: isize,
    pub(super) correlation: f64,
}

/// Linear stereo cross-correlation of two equal interleaved captures.
///
/// # Errors
///
/// Returns a message when the captures cannot prove a unique lag.
pub(super) fn offset(left: &[f32], right: &[f32]) -> Result<Offset, String> {
    if left.len() != right.len() || !left.len().is_multiple_of(2) {
        return Err("captures must contain the same number of stereo frames".to_owned());
    }
    if left.iter().chain(right).any(|sample| !sample.is_finite()) {
        return Err("captures contain non-finite samples".to_owned());
    }
    let frames = left.len() / 2;
    if frames < MIN_FRAMES {
        return Err("capture has no measurable window".to_owned());
    }
    let left = left.as_chunks::<2>().0;
    let right = right.as_chunks::<2>().0;
    let radius = BEAT_FRAMES.min(frames / 2);
    let energy_a = overlap_energy(left, radius);
    let energy_b = overlap_energy(right, radius);
    if energy_a[radius] <= f64::EPSILON || energy_b[radius] <= f64::EPSILON {
        return Err("silent capture cannot prove alignment".to_owned());
    }
    let dots = stereo_dots(left, right, radius);
    let bound = SEARCH_FRAMES.min(frames / 4);
    let mut correlations = vec![f64::NEG_INFINITY; dots.len()];
    let mut best = Offset {
        frames: 0,
        correlation: f64::NEG_INFINITY,
    };
    let mut best_index = None;
    for (index, dot) in dots.into_iter().enumerate() {
        let power = (energy_a[index] * energy_b[2 * radius - index]).sqrt();
        if power <= f64::EPSILON {
            continue;
        }
        let correlation = dot / power;
        correlations[index] = correlation;
        if correlation > best.correlation {
            best = Offset {
                frames: index.cast_signed() - radius.cast_signed(),
                correlation,
            };
            best_index = Some(index);
        }
    }
    let merged_neighbor = best_index
        .filter(|_| best.frames.unsigned_abs() <= ALIGNMENT_FRAMES)
        .and_then(|index| {
            [
                index.checked_sub(1),
                index
                    .checked_add(1)
                    .filter(|&next| next < correlations.len()),
            ]
            .into_iter()
            .flatten()
            .filter(|&neighbor| {
                (neighbor.cast_signed() - radius.cast_signed()).unsigned_abs() <= ALIGNMENT_FRAMES
            })
            .max_by(|&left_idx, &right_idx| {
                correlations[left_idx].total_cmp(&correlations[right_idx])
            })
        });
    let runner_up = correlations
        .into_iter()
        .enumerate()
        .filter(|&(index, _)| Some(index) != best_index && Some(index) != merged_neighbor)
        .map(|(_, correlation)| correlation)
        .fold(f64::NEG_INFINITY, f64::max);
    if best.correlation < MIN_CORRELATION
        || best.frames.unsigned_abs() >= bound
        || best.correlation - runner_up < MIN_PEAK_GAP
    {
        return Err(format!(
            "no unique correlation peak inside +/-{bound} frames: {best:?}, runner-up={runner_up}"
        ));
    }
    Ok(best)
}

fn overlap_energy(pcm: &[[f32; 2]], radius: usize) -> Vec<f64> {
    let power = |[l, r]: &[f32; 2]| f64::from(*l).powi(2) + f64::from(*r).powi(2);
    let mut energy = vec![0.0; 2 * radius + 1];
    energy[radius] = pcm.iter().map(power).sum();
    for shift in 1..=radius {
        energy[radius - shift] = energy[radius - shift + 1] - power(&pcm[shift - 1]);
        energy[radius + shift] = energy[radius + shift - 1] - power(&pcm[pcm.len() - shift]);
    }
    energy
}

/// Each left block contributes once. The right block includes both lag margins.
/// Packing stereo as complex samples makes the real correlation the stereo dot product.
fn stereo_dots(left: &[[f32; 2]], right: &[[f32; 2]], radius: usize) -> Vec<f64> {
    let size = (BLOCK_FRAMES.min(left.len()) + 2 * radius).next_power_of_two();
    let scale = num_traits::cast::<usize, f64>(size).expect("bounded FFT size");
    let mut planner = FftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(size);
    let inverse = planner.plan_fft_inverse(size);
    let mut a = vec![Complex::default(); size];
    let mut b = a.clone();
    let mut dots = vec![0.0; 2 * radius + 1];
    let pack = |[l, r]: &[f32; 2]| Complex::new(f64::from(*l), f64::from(*r));
    for start in (0..left.len()).step_by(BLOCK_FRAMES) {
        let end = (start + BLOCK_FRAMES).min(left.len());
        a.fill(Complex::default());
        b.fill(Complex::default());
        for (bin, frame) in a.iter_mut().zip(&left[start..end]) {
            *bin = pack(frame);
        }
        let window = &right[start.saturating_sub(radius)..(end + radius).min(right.len())];
        for (bin, frame) in b[radius.saturating_sub(start)..].iter_mut().zip(window) {
            *bin = pack(frame);
        }
        forward.process(&mut a);
        forward.process(&mut b);
        for (x, y) in a.iter_mut().zip(&b) {
            *x = x.conj() * y;
        }
        inverse.process(&mut a);
        for (dot, bin) in dots.iter_mut().zip(&a) {
            *dot += bin.re / scale;
        }
    }
    dots
}

fn click_track(frames: usize) -> Vec<f32> {
    let mut pcm = vec![0.0; frames * 2];
    let clicks = [
        (5, 0.9, -0.4),
        (11, -0.5, 0.8),
        (19, 0.7, 0.2),
        (27, 0.4, -0.6),
        (417, 0.9, -0.4),
        (983, -0.5, 0.8),
        (1_797, 0.7, 0.2),
        (3_003, 0.4, -0.6),
    ];
    for (index, left, right) in clicks {
        if index < frames {
            pcm[index * 2] = left;
            pcm[index * 2 + 1] = right;
        }
    }
    pcm
}

fn delayed(source: &[f32], delay: usize, gain: f32) -> Vec<f32> {
    let mut late = vec![0.0; source.len()];
    for (sample, target) in source.iter().zip(late.iter_mut().skip(delay * 2)) {
        *target = sample * gain;
    }
    late
}

#[kithara::test(native)]
fn correlation_finds_signed_frame_offsets_and_lossy_gain() {
    let truth = click_track(4_096);
    for delay in [0, 1, 2, 127] {
        let late = delayed(&truth, delay, 0.7);
        let expected = isize::try_from(delay).expect("bounded test offset");
        let measured = offset(&truth, &late).expect("delayed signal");
        assert_eq!(measured.frames, expected);
        assert_eq!(
            measured.frames.unsigned_abs() <= ALIGNMENT_FRAMES,
            delay <= 1
        );
        assert_eq!(
            offset(&late, &truth).expect("advanced signal").frames,
            -expected
        );
    }
}

#[kithara::test(native)]
fn correlation_rejects_missing_or_invalid_evidence() {
    assert!(offset(&[], &[]).is_err());
    assert!(offset(&[0.0; 128], &[0.0; 128]).is_err());
    assert!(offset(&[1.0; 128], &[1.0; 126]).is_err());
    assert!(offset(&[1.0; 127], &[1.0; 127]).is_err());
    assert!(offset(&[1.0; 14], &[1.0; 14]).is_err());
    assert!(offset(&[f32::NAN; 128], &[1.0; 128]).is_err());
    assert!(offset(&[f32::INFINITY; 128], &[1.0; 128]).is_err());
    let truth = click_track(64);
    let bound = SEARCH_FRAMES.min(64 / 4);
    let peaked = delayed(&truth, bound, 1.0);
    assert!(offset(&truth, &peaked).is_err());
}

#[kithara::test(native)]
fn correlation_rejects_ambiguous_peaks() {
    let constant = [1.0; 128];
    assert!(offset(&constant, &constant).is_err());
    let repeated = click_track(32).repeat(8);
    assert!(offset(&repeated, &repeated).is_err());
    let mut single = [0.0; 128];
    single[64] = 1.0;
    let mut double = single;
    double[80] = 0.999_99;
    assert!(offset(&single, &double).is_err());
}

#[kithara::test(native)]
fn a_whole_beat_displacement_cannot_pass_as_zero_lag() {
    let signal = two_deck_alignment_signal();
    let stereo: Vec<_> = (0..5 * BEAT_FRAMES)
        .flat_map(|frame| [f32::from(signal.sample(frame, TWO_DECK_ALIGNMENT_SAMPLE_RATE)); 2])
        .collect();
    let capture = &stereo[..8 * BEAT_FRAMES];
    assert_eq!(offset(capture, capture).expect("distinct beats").frames, 0);
    assert!(offset(capture, &stereo[2 * BEAT_FRAMES..]).is_err());
}

#[kithara::test(native)]
fn stereo_lag_crosses_the_fft_block_boundary_in_both_directions() {
    let mut source = vec![0.0; 2 * (BLOCK_FRAMES + 64)];
    source[2 * BLOCK_FRAMES - 1] = 1.0;
    let late = delayed(&source, 7, 0.5);
    assert_eq!(offset(&source, &late).expect("late click").frames, 7);
    assert_eq!(offset(&late, &source).expect("early click").frames, -7);
}

#[kithara::test(native)]
fn correlation_handles_half_sample_ties_only_inside_alignment_tolerance() {
    let truth = click_track(4_096);
    let delayed_one = delayed(&truth, 1, 1.0);
    let delayed_two = delayed(&truth, 2, 1.0);
    let blend = |first: &[f32], second: &[f32]| -> Vec<f32> {
        first
            .iter()
            .zip(second)
            .map(|(a, b)| 0.5 * (a + b))
            .collect()
    };

    let half_late = blend(&truth, &delayed_one);
    let measured = offset(&truth, &half_late).expect("half-sample lag inside tolerance");
    assert!(measured.frames.unsigned_abs() <= ALIGNMENT_FRAMES);
    let mirrored = offset(&half_late, &truth).expect("negative half-sample lag inside tolerance");
    assert!(mirrored.frames.unsigned_abs() <= ALIGNMENT_FRAMES);

    let boundary_late = blend(&delayed_one, &delayed_two);
    assert!(offset(&truth, &boundary_late).is_err());
    assert!(offset(&boundary_late, &truth).is_err());

    let three_point: Vec<f32> = truth
        .iter()
        .zip(&delayed_one)
        .zip(&delayed_two)
        .map(|((a, b), c)| (a + b + c) / 3.0)
        .collect();
    assert!(offset(&delayed_one, &three_point).is_err());
}
