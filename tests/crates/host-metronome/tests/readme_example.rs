use kithara::host::MetronomeConfig;
use kithara_config::CheckedConfig;

#[kithara::test(native)]
fn readme_host_metronome_example() {
    let valid = MetronomeConfig::builder().level(0.5).duck(0.25).build();
    assert!(valid.validated().is_ok());
    assert_eq!(valid.level(), 0.5);

    let invalid = MetronomeConfig::builder().level(0.0).build();
    assert!(invalid.validated().is_err());
}
