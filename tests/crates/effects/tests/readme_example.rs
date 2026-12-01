use std::num::NonZeroU32;

use kithara::effects::filter::{FilterSettings, Kind};

#[kithara::test(native)]
fn readme_effects_example() {
    let rate = NonZeroU32::new(48_000).expect("non-zero rate");
    let settings = FilterSettings::default();
    assert!(settings.response(rate, 0.0).is_none());

    let (lp_kind, lp_edge) = settings.response(rate, -0.1).expect("low-pass edge");
    let (_, lp_deep) = settings.response(rate, -0.9).expect("deep low-pass");
    assert_eq!(lp_kind, Kind::LowPass);
    assert!(lp_deep < lp_edge);

    let (hp_kind, hp_cutoff) = settings.response(rate, 0.9).expect("high-pass cutoff");
    assert_eq!(hp_kind, Kind::HighPass);
    assert!(hp_cutoff > 0.0);
}
