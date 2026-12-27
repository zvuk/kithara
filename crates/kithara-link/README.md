<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-link.svg)](https://crates.io/crates/kithara-link)
[![docs.rs](https://docs.rs/kithara-link/badge.svg)](https://docs.rs/kithara-link)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-link

Track and Host decorators that synchronize decks to one Host tempo trajectory.
Compose `LinkedFactory` with `Queue`, then register it with `LinkedHost`.
Pure placement and tempo mathematics belong to `kithara-sync` and are re-exported
from this crate; receipt-driven custody remains in the decorators.

Compose `LinkedFactory` with `PlayerFactory` or `Queue`, then register synchronized or `Unlinked` decks with `LinkedHost`:

```rust
use std::num::{NonZeroU16, NonZeroU32};

use kithara_events::TrackId;
use kithara_link::{LinkedConfig, LinkedFactory, LinkedPlayer, SyncStatus, Unlinked};
use kithara_play::{Player, PlayerConfig, PlayerFactory, TrackFactory, TrackSettings};
use kithara_signal::SessionFrame;
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rate = NonZeroU32::new(48_000).expect("non-zero rate");
    let step = TempoStep { frame: SessionFrame::new(0), beat: SessionBeat::default(), tempo: Tempo::new(128.0)? };
    let trajectory = TempoTrajectory::new(step, NonZeroU16::new(4).expect("4/4"), rate);
    let mut factory = LinkedFactory::new(LinkedConfig::builder().inner(PlayerFactory).trajectory(trajectory).build());
    factory.set_synced(true);
    let cfg = || PlayerConfig::builder().item(TrackId::allocate()).settings(TrackSettings::default()).build();
    let linked = factory.track(cfg())?;
    let _ordinary = Unlinked::new(PlayerFactory.track(cfg())?);
    assert!(factory.synced() && linked.synced());
    assert!(matches!(linked.snapshot().sync, SyncStatus::WaitingForGrid { .. }));
    Ok(())
}
```

`LinkedHostCommand::ToggleSync` inverts the owner intent in command order.
Use `Sync` to set an explicit value. Read `TrackSnapshot.sync` for the request,
progress, and Host revision of the last operation the mixer consumed.
Only `On` and `Correcting` confirm playback. A scheduled frame can precede playback.

`Host::send` returns the owner's answer ticket. Ordinary answers confirm
admission; Release waits for scope retirement. Executor receipts confirm that a
timed operation took effect.
