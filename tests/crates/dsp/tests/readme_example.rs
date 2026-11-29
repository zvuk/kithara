use kithara::dsp::sanitize;

#[kithara::test(native)]
fn readme_dsp_example() {
    let mut samples = [f32::NAN, 0.25_f32];
    sanitize(&mut samples);
    assert_eq!(samples, [0.0, 0.25]);
}
