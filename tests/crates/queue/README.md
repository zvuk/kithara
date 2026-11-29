# kithara-queue-tests

Tests the queue API, loading, playback, and track advancement.

Zvuk provider contracts live in `queue-zvuk`; live network playback and device
contracts live in `queue-network`. All packages link the shared test dylib.

## Usage

```rust
use kithara::queue::Transition;

#[kithara::test(native)]
fn readme_queue_example() {
    assert_eq!(Transition::None, Transition::None);
}
```
