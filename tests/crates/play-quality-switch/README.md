# kithara-play-quality-switch-tests

Tests player quality-switch audio continuity, timeline alignment, and underrun resistance.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-quality-switch-tests)'`.

## Usage

```rust
use kithara_integration_tests::cochlea::percentile_f32;

#[kithara::test(native)]
fn readme_play_quality_switch_example() {
    let mut samples: Vec<f32> = (0..=100_u8).rev().map(f32::from).collect();
    assert_eq!(percentile_f32(&mut samples, 50, 100), 50.0);
    assert_eq!(percentile_f32(&mut samples, 99, 100), 99.0);
}
```
