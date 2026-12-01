# kithara-queue-network-tests

Tests queue playback against live network streams and a real output device.

Public network checks retain the `network` feature gate; device checks retain
the `network-manual` gate. No live test runs in the default suite.

## Usage

```rust
use ::kithara::queue::{CrossfadeCurve, CrossfadeSettings, QueueSettings};
use kithara_integration_tests::kithara;

#[kithara::test(native)]
fn readme_queue_network_example() {
    let crossfade = CrossfadeSettings::builder()
        .duration(2.5)
        .curve(CrossfadeCurve::EqualPower)
        .depth(0.8)
        .position(0.5)
        .build()
        .expect("valid crossfade settings");
    let settings = QueueSettings::builder()
        .gapless(true)
        .crossfade(crossfade)
        .build();
    assert!(settings.gapless());
    assert_eq!(settings.crossfade().duration, 2.5);
}
```
