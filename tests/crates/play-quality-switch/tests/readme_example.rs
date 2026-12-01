use kithara_integration_tests::cochlea::percentile_f32;

#[kithara::test(native)]
fn readme_play_quality_switch_example() {
    let mut samples: Vec<f32> = (0..=100_u8).rev().map(f32::from).collect();
    assert_eq!(percentile_f32(&mut samples, 50, 100), 50.0);
    assert_eq!(percentile_f32(&mut samples, 99, 100), 99.0);
}
