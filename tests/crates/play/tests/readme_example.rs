use kithara::play::{CrossfadeCurve, CrossfadeSettings};

#[kithara::test(native)]
fn readme_play_example() {
    let settings = CrossfadeSettings::builder()
        .duration(2.0)
        .curve(CrossfadeCurve::EqualPower)
        .depth(1.0)
        .position(0.5)
        .build()
        .expect("valid crossfade settings");
    let (fade_out, fade_in) = settings.gains(0.5);
    assert!((fade_out * fade_out + fade_in * fade_in - 1.0).abs() < 1e-5);

    assert!(
        CrossfadeSettings::builder()
            .duration(-1.0)
            .curve(CrossfadeCurve::Linear)
            .depth(1.0)
            .position(0.5)
            .build()
            .is_err()
    );
}
