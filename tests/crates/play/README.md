# kithara-play-tests

Tests player core lifecycle, track advancement, parameter smoothing, and worker load.

Quality-switch continuity lives in `kithara-play-quality-switch-tests`, resource regressions live in `kithara-play-resource-tests`, seek regressions live in `kithara-play-seek-tests`, and sustained real-time continuity stress lives in `kithara-play-stress-tests`.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-tests)'`.

## Usage

```rust
use kithara::play::{CrossfadeCurve, CrossfadeSettings};

#[kithara::test(native)]
fn readme_play_example() {
    let settings = CrossfadeSettings::builder()
        .duration(2.0)
        .curve(CrossfadeCurve::EqualPower)
        .depth(1.0)
        .position(0.5)
        .build()
        .expect("valid crossfade settings");
    let (fade_out, fade_in) = settings.gains(0.5);
    assert!((fade_out * fade_out + fade_in * fade_in - 1.0).abs() < 1e-5);

    assert!(
        CrossfadeSettings::builder()
            .duration(-1.0)
            .curve(CrossfadeCurve::Linear)
            .depth(1.0)
            .position(0.5)
            .build()
            .is_err()
    );
}
```
