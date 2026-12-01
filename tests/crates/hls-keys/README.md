# kithara-hls-keys-tests

Tests for HLS key processing and encrypted-stream byte integrity.

Run this package's tests with `just test run --lane=hls --narrow='package(kithara-hls-keys-tests)'`.

[HLS contracts](https://github.com/zvuk/kithara/wiki/kithara-hls).

## Usage

```rust
use ::kithara::drm::{DecryptContext, aes128_cbc_process_chunk};
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_hls_keys_example() {
    let mut ctx = DecryptContext::new([0_u8; 16], [0_u8; 16]);
    let mut unaligned_out = [0_u8; 7];
    assert!(aes128_cbc_process_chunk(&[0_u8; 7], &mut unaligned_out, &mut ctx, true).is_err());

    let cipher = [0_u8; 16];
    let mut plain = [0_u8; 16];
    let written = aes128_cbc_process_chunk(&cipher, &mut plain, &mut ctx, false)
        .expect("block-aligned AES-128-CBC decrypt");
    assert_eq!(written, 16);
    assert_ne!(plain, cipher);
}
```
