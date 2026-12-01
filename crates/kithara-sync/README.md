<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-sync.svg)](https://crates.io/crates/kithara-sync)
[![docs.rs](https://docs.rs/kithara-sync/badge.svg)](https://docs.rs/kithara-sync)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-sync

Pure synchronization mathematics: sided entry placement, grid coverage, phase
error, bounded speed correction, and continuous Host tempo
trajectories. It owns no player, renderer, group topology, or receipt custody.

## Usage

Construct a `TempoTrajectory` from a `TempoStep`, meter, and output sample rate.
Prepare a `SourceGrid` from validated `TrackGrid` geometry, the decoded sample
rate and an optional decoded frame count. Completeness requires a final model
and that known decoded endpoint; document duration alone does not establish it.
Use `entry(&trajectory, &grid, position, Bound::AtOrAfter(frame))` or
`Bound::AtOrBefore(frame)` to find the nearest in-phase entry while preserving
the media position, expressed as `kithara_platform::time::Duration`.
`phase_error` reports beat phase, and `speed` uses the source's local beat
interval at the requested media position and Host frame.

```rust
use std::num::{NonZeroU16, NonZeroU32};

use kithara_signal::SessionFrame;
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let meter = NonZeroU16::new(4).expect("non-zero beats per bar");
    let rate = NonZeroU32::new(48_000).expect("non-zero sample rate");
    let start = TempoStep {
        frame: SessionFrame::new(0),
        beat: SessionBeat::default(),
        tempo: Tempo::new(120.0)?,
    };
    let mut trajectory = TempoTrajectory::new(start, meter, rate);
    trajectory.push(SessionFrame::new(48_000), Tempo::new(140.0)?)?;

    let at_step = trajectory.beat_at(SessionFrame::new(48_000));
    assert!((f64::from(at_step) - 2.0).abs() < 1e-6);
    assert!(f64::from(trajectory.beat_at(SessionFrame::new(96_000))) > 4.3);
    assert_eq!(trajectory.frame_at(at_step), SessionFrame::new(48_000));
    Ok(())
}
```

See the [Sync contract](https://github.com/zvuk/kithara/wiki/kithara-sync).
