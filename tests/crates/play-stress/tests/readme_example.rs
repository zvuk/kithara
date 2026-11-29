use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_stress_example() {
    let src = ResourceSrc::parse("https://example.test/stress.flac").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
