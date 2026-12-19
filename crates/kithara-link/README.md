<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-link.svg)](https://crates.io/crates/kithara-link)
[![docs.rs](https://docs.rs/kithara-link/badge.svg)](https://docs.rs/kithara-link)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-link

Track and Host decorators that synchronize decks to the accepted Host tempo plan.
Compose `LinkedFactory` with `Queue`, then register it with `LinkedHost`.
Pure placement and tempo mathematics belong to `kithara-sync` and are re-exported
from this crate; receipt-driven custody remains in the decorators.

Compose `LinkedFactory` with `PlayerFactory` or `Queue`, then register synchronized or `Unlinked` decks with `LinkedHost`:

```rust
use kithara_events::TrackId;
use kithara_link::{LinkedConfig, LinkedFactory, LinkedPlayer, SyncStatus, Unlinked};
use kithara_play::{Player, PlayerConfig, PlayerFactory, TrackFactory, TrackSettings};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut factory = LinkedFactory::new(LinkedConfig::builder().inner(PlayerFactory).build());
    factory.set_synced(true);
    let cfg = || PlayerConfig::builder().item(TrackId::allocate()).settings(TrackSettings::default()).build();
    let linked = factory.track(cfg())?;
    let _ordinary = Unlinked::new(PlayerFactory.track(cfg())?);
    assert!(factory.synced() && linked.synced() && linked.snapshot().sync == SyncStatus::On);
    Ok(())
}
```

`Host::send` returns the owner's answer ticket. Ordinary answers confirm
admission; Release waits for scope retirement. Executor receipts confirm that a
timed operation took effect.
