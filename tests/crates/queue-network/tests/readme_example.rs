use ::kithara::play::ResourceSrc;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_network_example() {
    let src = ResourceSrc::parse("https://example.test/live.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
