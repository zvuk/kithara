# kithara-play-stress-tests

Tests sustained real-time FLAC player continuity and quality-switch stress.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-stress-tests)'`.

## Usage

```rust
use kithara_integration_tests::bufpool_ext::{pools_with_budget, sample_buffer};

#[kithara::test(native)]
fn readme_play_stress_example() {
    let pools = pools_with_budget(1024 * 1024);
    {
        let samples = sample_buffer(&pools, &[0.25_f32, -0.5, 0.75]);
        assert_eq!(samples.as_ref(), &[0.25_f32, -0.5, 0.75]);
    }
    let reused = sample_buffer(&pools, &[1.0_f32, -1.0]);
    assert_eq!(reused.len(), 2);
}
```
