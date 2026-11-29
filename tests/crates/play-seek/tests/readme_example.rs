use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_seek_example() {
    let src = ResourceSrc::parse("https://example.test/seek.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
