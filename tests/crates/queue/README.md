# kithara-queue-tests

Tests the queue API, loading, playback, and track advancement.

Zvuk provider contracts live in `queue-zvuk`; live network playback and device
contracts live in `queue-network`. All packages link the shared test dylib.

## Usage

```rust
use kithara::queue::{NavigationState, PlaybackOrder, RepeatMode};

#[kithara::test(native)]
fn readme_queue_example() {
    let mut nav = NavigationState::new(8);
    assert_eq!(nav.playback_order(), PlaybackOrder::Sequential);
    assert_eq!(nav.history_limit(), 8);

    nav.set_repeat(RepeatMode::All);
    assert_eq!(nav.repeat_mode(), RepeatMode::All);
}
```
