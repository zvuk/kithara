# kithara-host-tests

Host mixing, mix-tap, deck FX, deck membership, underrun, and offline recording tests that need a rendered session live in [`tests`](tests).

Host ownership contracts that need no rendering are crate tests in `kithara-host`.

## Usage

```rust
use kithara::host::{CrossfaderBus, crossfader_gain};

#[kithara::test(native)]
fn readme_host_example() {
    let left = crossfader_gain(CrossfaderBus::A, 0.5).expect("valid center position");
    let right = crossfader_gain(CrossfaderBus::B, 0.5).expect("valid center position");
    assert!((left * left + right * right - 1.0).abs() < 1e-5);
    assert_eq!(
        crossfader_gain(CrossfaderBus::Bypass, 0.0).expect("valid bypass"),
        1.0
    );
    assert!(crossfader_gain(CrossfaderBus::A, 1.5).is_err());
}
```
