use kithara_test_utils::kithara;

use super::TpdfDither;

#[kithara::test]
fn seed_zero_noise_moments_and_quantized_error() {
    let mut noise = TpdfDither::new(0);
    let mut quantizer = noise.clone();
    let mut sum = 0.0;
    let mut squares = 0.0;
    let mut products = 0.0;
    let mut previous = 0.0;
    let mut error = 0.0;
    let mut prefix = Vec::new();
    let count = 1 << 18;
    for index in 0..count {
        let draw = noise.noise();
        assert!(draw.abs() < 1.0);
        sum += draw;
        squares += draw * draw;
        if index % 2 == 0 {
            previous = draw;
        } else {
            products += previous * draw;
        }
        let code = quantizer.quantize(0.25 / 32768.0);
        if index < 8 {
            prefix.push(code);
        }
        let delta = f64::from(code) - 0.25;
        assert!(delta.abs() <= 1.5);
        error += delta;
    }
    assert_eq!(prefix, [1, -1, 0, 0, 0, 0, 0, 0]);
    assert!((sum / f64::from(count)).abs() < 0.005);
    assert!((squares / f64::from(count) - 1.0 / 6.0).abs() < 0.005);
    assert!((products / f64::from(count / 2)).abs() < 0.005);
    assert!((error / f64::from(count)).abs() < 0.005);
    assert_eq!(quantizer.state(), noise.state());
}
