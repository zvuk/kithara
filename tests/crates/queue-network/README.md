# kithara-queue-network-tests

Tests queue playback against live network streams and a real output device.

Public network checks retain the `network` feature gate; device checks retain
the `network-manual` gate. No live test runs in the default suite.

## Usage

```rust
use ::kithara::play::ResourceSrc;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_network_example() {
    let src = ResourceSrc::parse("https://example.test/live.m3u8").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
