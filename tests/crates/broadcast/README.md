# kithara-broadcast-tests

Integration tests for the public `kithara::broadcast` facade live in
[`tests`](tests). Live packaging and origin contracts compile only when the
broadcast lane selects this package feature.

## Usage

```rust
use kithara::broadcast::BroadcastConfigPatch;

#[kithara::test(native)]
fn readme_broadcast_example() {
    let patch = BroadcastConfigPatch::default();
    let _ = patch;
}
```
