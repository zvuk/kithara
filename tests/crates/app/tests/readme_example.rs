use kithara_app_library::Playable;

#[kithara::test(native)]
fn readme_app_example() {
    let playable = Playable::new("https://example.test/track.mp3".to_owned());
    assert!(playable.validate().is_ok());

    let empty = Playable::new(String::new());
    assert!(empty.validate().is_err());
}
