use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_resource_example() {
    let src = ResourceSrc::parse("https://example.test/resource.mp3").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
