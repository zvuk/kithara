# kithara-host-real-media-tests

No-SYNC real-media host playback matrix and continuity oracles across decoded fixture tracks live in [`tests`](tests).

Run this suite with `just test run -p kithara-host-real-media-tests`. Host ownership contracts that need no rendering remain crate tests in `kithara-host`.

## Usage

```rust
use std::f32::consts::TAU;

use kithara_integration_tests::cochlea::CochleaReport;

#[kithara::test(native)]
fn readme_host_real_media_example() {
    let mut pcm = Vec::with_capacity(4_800 * 2);
    for frame in 0..4_800_u16 {
        let sample = 0.25 * (TAU * 440.0 * f32::from(frame) / 48_000.0).sin();
        pcm.push(sample);
        pcm.push(sample);
    }

    let report = CochleaReport::measure(&pcm, 2, 48_000);
    assert_eq!(report.clipped_samples, 0);
    assert!(!report.true_peak_over_0dbtp);
    assert!(report.sample_peak_dbfs.is_some());
}
```
