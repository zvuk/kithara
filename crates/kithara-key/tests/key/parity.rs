use kithara_key::Mode;
use kithara_test_utils::kithara;

use crate::recipe::{estimate_whole, goldens, render};

#[kithara::test(timeout(Long))]
#[case::c_major("c_major")]
#[case::g_major("g_major")]
#[case::e_flat_major("e_flat_major")]
#[case::f_sharp_major("f_sharp_major")]
#[case::a_minor("a_minor")]
#[case::e_minor("e_minor")]
#[case::c_sharp_minor("c_sharp_minor")]
#[case::f_minor("f_minor")]
fn every_tonal_fixture_matches_key_extractor(#[case] name: &str) {
    const STRENGTH_TOLERANCE: f32 = 1e-3;
    const KEY_NAMES_FROM_A: [&str; 12] = [
        "A", "Bb", "B", "C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab",
    ];

    let goldens = goldens();
    assert_eq!(
        goldens
            .fixtures
            .iter()
            .filter(|recipe| recipe.golden.is_some())
            .count(),
        8,
        "update the parity cases when the tonal fixture set changes"
    );
    let recipe = goldens
        .fixtures
        .iter()
        .find(|recipe| recipe.name == name)
        .expect("the named tonal fixture exists");
    let golden = recipe
        .golden
        .as_ref()
        .expect("the tonal fixture has a golden");
    let estimate = estimate_whole(&render(recipe, goldens.sample_rate), goldens.sample_rate)
        .unwrap_or_else(|| panic!("{}: no key", recipe.name));
    let key = estimate.key();
    let name = KEY_NAMES_FROM_A[(usize::from(key.tonic.semitone()) + 3) % 12];
    let scale = match key.mode {
        Mode::Major => "major",
        Mode::Minor => "minor",
    };
    let delta = (estimate.strength() - golden.strength).abs();
    assert_eq!(name, golden.key, "{}", recipe.name);
    assert_eq!(scale, golden.scale, "{}", recipe.name);
    assert!(
        delta <= STRENGTH_TOLERANCE,
        "{}: strength delta {delta:.2e}",
        recipe.name
    );
}
