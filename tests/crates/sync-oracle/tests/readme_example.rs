use kithara_integration_tests::kithara;
use kithara_test_fixtures::assets::by_name;

#[kithara::test(native)]
fn readme_sync_oracle_example() {
    assert!(by_name("rhythm_wav_deck_a_120bpm_48k").is_some());
    assert!(by_name("missing_fixture").is_none());
}
