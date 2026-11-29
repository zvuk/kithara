# kithara-decode-tests

Integration tests for codec regressions, priming delay, visible duration, MP3 grid clock, fixture decoding, and phase continuity through `kithara::decode`.

Regular and fixture-heavy decoder contracts live in [`tests`](tests); seek and timeline coverage lives in `kithara-decode-seek-tests`, and gapless decoder coverage lives in `kithara-decode-gapless-tests`.

## Usage

```rust
use kithara::decode::GaplessMode;

#[kithara::test(native)]
fn readme_decode_example() {
    assert_eq!(GaplessMode::CodecPriming, GaplessMode::CodecPriming);
}
```
