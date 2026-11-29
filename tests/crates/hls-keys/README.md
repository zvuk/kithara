# kithara-hls-keys-tests

Tests for HLS key processing and encrypted-stream byte integrity.

Run this package's tests with `just test run --lane=hls --narrow='package(kithara-hls-keys-tests)'`.

[HLS contracts](https://github.com/zvuk/kithara/wiki/kithara-hls).

## Usage

```rust
use ::kithara::drm::DecryptContext;
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_hls_keys_example() {
    let _ctx = DecryptContext::new([0_u8; 16], [0_u8; 16]);
}
```
