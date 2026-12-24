use kithara_integration_tests::kithara;
use rustfft::{FftPlanner, num_complex::Complex};

/// One output frame is the shared limit for every codec and event window.
pub(super) const ALIGNMENT_FRAMES: usize = 1;
const SEARCH_FRAMES: usize = 8_192;
const MIN_FRAMES: usize = 8;
const MIN_CORRELATION: f64 = 0.5;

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
    let size = frames
        .checked_mul(2)
        .map(usize::next_power_of_two)
        .ok_or_else(|| "FFT length overflows".to_owned())?;
    let (mut left_l, mut left_r, energy_a) = stereo_spectra(left, size);
    let (mut right_l, mut right_r, energy_b) = stereo_spectra(right, size);
    if energy_a[frames] <= f64::EPSILON || energy_b[frames] <= f64::EPSILON {
        return Err("silent capture cannot prove alignment".to_owned());
    }
    let mut planner = FftPlanner::<f64>::new();
    let forward = planner.plan_fft_forward(size);
    forward.process(&mut left_l);
    forward.process(&mut left_r);
    forward.process(&mut right_l);
    forward.process(&mut right_r);
    let mut spectrum: Vec<Complex<f64>> = left_l
        .iter()
        .zip(&left_r)
        .zip(right_l.iter().zip(&right_r))
        .map(|((a_l, a_r), (b_l, b_r))| a_l.conj() * b_l + a_r.conj() * b_r)
        .collect();
    planner.plan_fft_inverse(size).process(&mut spectrum);
    let bound = SEARCH_FRAMES.min(frames / 4);
    let bound = isize::try_from(bound).map_err(|error| error.to_string())?;
    let scale = num_traits::cast::<usize, f64>(size).ok_or("FFT size exceeds f64")?;
    let mut best = Offset {
        frames: 0,
        correlation: f64::NEG_INFINITY,
    };
    for lag in -bound..=bound {
        let shift = lag.unsigned_abs();
        let (start_a, start_b) = if lag < 0 { (shift, 0) } else { (0, shift) };
        let count = frames - shift;
        let power_a = energy_a[start_a + count] - energy_a[start_a];
        let power_b = energy_b[start_b + count] - energy_b[start_b];
        let power = (power_a * power_b).sqrt();
        if power <= f64::EPSILON {
            continue;
        }
        let index = if lag < 0 { size - shift } else { shift };
        let correlation = spectrum[index].re / (scale * power);
        if correlation > best.correlation
            || (correlation == best.correlation && shift < best.frames.unsigned_abs())
        {
            best = Offset {
                frames: lag,
                correlation,
            };
        }
    }
    if best.correlation < MIN_CORRELATION || best.frames.unsigned_abs() == bound.unsigned_abs() {
        return Err(format!(
            "no unambiguous correlation peak inside +/-{bound} frames: {best:?}"
        ));
    }
    Ok(best)
}

type StereoSpectra = (Vec<Complex<f64>>, Vec<Complex<f64>>, Vec<f64>);

fn stereo_spectra(pcm: &[f32], size: usize) -> StereoSpectra {
    let mut left = vec![Complex::new(0.0, 0.0); size];
    let mut right = vec![Complex::new(0.0, 0.0); size];
    let mut energy = Vec::with_capacity(pcm.len() / 2 + 1);
    energy.push(0.0);
    let mut total = 0.0;
    for (frame, (left_bin, right_bin)) in pcm
        .as_chunks::<2>()
        .0
        .iter()
        .zip(left.iter_mut().zip(&mut right))
    {
        let sample_l = f64::from(frame[0]);
        let sample_r = f64::from(frame[1]);
        left_bin.re = sample_l;
        right_bin.re = sample_r;
        total += sample_l * sample_l + sample_r * sample_r;
        energy.push(total);
    }
    (left, right, energy)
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
