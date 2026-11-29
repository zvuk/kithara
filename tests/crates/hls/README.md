# kithara-hls-tests

Tests for HLS streaming and playback through the public facade.

Run this package's tests with `just test run --lane=hls --narrow='package(kithara-hls-tests)'`.

[HLS contracts](https://github.com/zvuk/kithara/wiki/kithara-hls).

## Usage

```rust
use kithara::hls::AbrMode;

#[kithara::test(native)]
fn readme_hls_example() {
    assert!(matches!(AbrMode::Auto(None), AbrMode::Auto(None)));
}
```
