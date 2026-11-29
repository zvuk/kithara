# kithara-audio-tests

Integration tests for the public `kithara::audio` facade live in [`tests`](tests).
The package owns regular and allocation-heavy audio binaries so edits in other
domains can reuse both compiled artifacts.

## Usage

```rust
use std::num::NonZeroU32;

use kithara::signal::AudioSpec;

#[kithara::test(native)]
fn readme_audio_example() {
    let spec = AudioSpec::new(2, NonZeroU32::new(48_000).expect("non-zero rate"));
    assert_eq!(spec.channels, 2);
}
```
