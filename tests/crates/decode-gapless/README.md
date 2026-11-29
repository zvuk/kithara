# kithara-decode-gapless-tests

Integration tests for gapless decoding, MP3 ID3/LAME gapless metadata, encoding parity, HLS gapless generation, and offline end-to-end gapless transitions.

Run this package's tests with `just test run --lane=decode --narrow='package(kithara-decode-gapless-tests)'`.

## Usage

```rust
use kithara::decode::GaplessMode;

#[kithara::test(native)]
fn readme_decode_gapless_example() {
    assert_eq!(GaplessMode::default(), GaplessMode::CodecPriming);
}
```
