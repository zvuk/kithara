# kithara-host-tests

Host mixing, mix-tap, deck FX, deck membership, underrun, and offline recording tests that need a rendered session live in [`tests`](tests).

Host ownership contracts that need no rendering are crate tests in `kithara-host`.

## Usage

```rust
use kithara::host::HostSettings;

#[kithara::test(native)]
fn readme_host_example() {
    let _settings = HostSettings::builder().build();
}
```
