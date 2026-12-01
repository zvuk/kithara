# kithara-queue-zvuk-tests

Tests Zvuk cipher, DRM, and production-stream contracts through the queue.

The offline cipher suite runs by default; public CDN and corporate-network
checks retain the `network` and `network-manual` feature gates.

## Usage

```rust
use ::kithara::drm::UniqueBinaryCipher;
use bytes::Bytes;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_zvuk_example() {
    let cipher = UniqueBinaryCipher::new("test-key");
    let input = Bytes::from_static(&[1_u8; 16]);
    let first = cipher.decrypt(&input);
    let second = cipher.decrypt(&input);
    assert_eq!(first.len(), 16);
    assert_ne!(first, input);
    assert_eq!(first, second);
}
```
