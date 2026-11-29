use ::kithara::play::ResourceSrc;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_zvuk_example() {
    let src = ResourceSrc::parse("https://example.test/track.mp3").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
