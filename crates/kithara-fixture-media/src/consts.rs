pub(crate) static SINC: [[f32; 65]; 16] = coefficients(include_bytes!(concat!(
    env!("OUT_DIR"),
    "/true_peak_sinc.f32le"
)));
pub(crate) static WINDOW: [[f32; 65]; 16] = coefficients(include_bytes!(concat!(
    env!("OUT_DIR"),
    "/true_peak_window.f32le"
)));

/// Taps on each side of the interpolated point, half of every 65-tap phase.
pub(crate) const HALF_WIDTH: i16 = 32;

const fn coefficients(bytes: &[u8]) -> [[f32; 65]; 16] {
    assert!(bytes.len() == 16 * 65 * size_of::<f32>());
    let mut phases = [[0.0; 65]; 16];
    let mut phase = 0;
    while phase < phases.len() {
        let mut tap = 0;
        while tap < phases[phase].len() {
            let start = (phase * 65 + tap) * size_of::<f32>();
            phases[phase][tap] = f32::from_le_bytes([
                bytes[start],
                bytes[start + 1],
                bytes[start + 2],
                bytes[start + 3],
            ]);
            tap += 1;
        }
        phase += 1;
    }
    phases
}

/// The source tone at rates 0.5, 1, 2 and 4.
pub(crate) const RATE_RESPONSE_TONES_HZ: [f64; 4] = [440.0, 880.0, 1_760.0, 3_520.0];
/// Required magnitude ratio over every other candidate tone.
pub(crate) const RATE_RESPONSE_TONE_DOMINANCE_RATIO: f64 = 4.0;
/// Minimum signal level that excludes silence from tone detection.
pub(crate) const RATE_RESPONSE_MIN_SIGNAL_RMS: f64 = 0.003;
/// Tones of the four-tone stereo programme, in hertz.
pub(crate) const MULTITONE_TONES_HZ: [f64; 4] = [80.0, 440.0, 3_000.0, 10_000.0];
/// Amplitude of each tone of the four-tone stereo programme.
pub(crate) const MULTITONE_TONE_GAIN: f64 = 0.12;
/// Right plane of the four-tone stereo programme as a share of the left plane.
pub(crate) const MULTITONE_RIGHT_SHARE: f32 = 0.75;
