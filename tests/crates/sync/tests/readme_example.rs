use kithara::sync::Tempo;

#[kithara::test(native)]
fn readme_sync_example() {
    let tempo = Tempo::new(128.0).expect("valid tempo");
    assert_eq!(tempo.beats_per_minute(), 128.0);
    assert!(Tempo::new(0.0).is_err());
}
