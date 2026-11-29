# kithara-play-stress-tests

Tests sustained real-time FLAC player continuity and quality-switch stress.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-stress-tests)'`.

## Usage

```rust
use kithara::play::ResourceSrc;

#[kithara::test(native)]
fn readme_play_stress_example() {
    let src = ResourceSrc::parse("https://example.test/stress.flac").expect("valid URL");
    assert!(matches!(src, ResourceSrc::Url(_)));
}
```
