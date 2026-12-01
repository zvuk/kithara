# kithara-host-metronome-tests

Host metronome click timing, ducking, level, and tempo-ride beat-grid alignment tests live in [`tests`](tests).

Run this suite with `just test run -p kithara-host-metronome-tests`. Host ownership contracts that need no rendering remain crate tests in `kithara-host`.

## Usage

```rust
use kithara::host::MetronomeConfig;
use kithara_config::CheckedConfig;

#[kithara::test(native)]
fn readme_host_metronome_example() {
    let valid = MetronomeConfig::builder().level(0.5).duck(0.25).build();
    assert!(valid.validated().is_ok());
    assert_eq!(valid.level(), 0.5);

    let invalid = MetronomeConfig::builder().level(0.0).build();
    assert!(invalid.validated().is_err());
}
```
