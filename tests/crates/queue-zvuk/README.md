# kithara-queue-zvuk-tests

Tests Zvuk cipher, DRM, and production-stream contracts through the queue.

The offline cipher suite runs by default; public CDN and corporate-network
checks retain the `network` and `network-manual` feature gates.

## Usage

```rust
use ::kithara::play::ResourceSrc;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_zvuk_example() {
    let src = ResourceSrc::parse("https://example.test/track.mp3").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
