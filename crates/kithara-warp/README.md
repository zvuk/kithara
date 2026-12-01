<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-warp.svg)](https://crates.io/crates/kithara-warp)
[![docs.rs](https://docs.rs/kithara-warp/badge.svg)](https://docs.rs/kithara-warp)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-warp

Tempo for a playing track. `Warp<S>` wraps a decoded source and
`WarpRenderer` renders it at a speed, a ramp, or a sequence of steps
(`SpeedCurve`), with or without key lock, through a `kithara-stretch` engine.
`WarpMap` maps a track's beat grid onto the session grid for beat sync.

Every rendered chunk reports exactly which source frames it came from
(`AudioChunkInfo::source_span`), and fractional phase survives block
boundaries, seeks, and engine changes. Engine latency is absorbed during
preparation, not by the consumer.

Enable at least one engine: `stretch-signalsmith`, `stretch-bungee`,
`stretch-glide`, or `stretch-identity`. The `render` feature adds the
renderer; beat-map geometry is available without it.

## Usage

```rust
use std::num::NonZeroU32;

use kithara_beat::{BeatGridModel, BeatGridState as WireState, GridBeat, RawBeatGrid, SCHEMA_VERSION};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use kithara_warp::{
    AssetAxis, AssetExtent, Beat, BeatAlignment, BeatGridId, BeatGridQuery, BeatGridRevision,
    BeatGridSnapshot, MapPoint, Pitch, PitchStep, WarpMap, WarpMapRevision,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rate = NonZeroU32::new(48_000).expect("non-zero rate");
    let beats = (0..4).map(|i| GridBeat { at: f64::from(i) * 0.5, ordinal: i64::from(i), confidence: Some(1.0) }).collect();
    let raw = RawBeatGrid {
        state: WireState::Final, duration: Some(2.0), meter: None, model_id: "track".into(),
        beats, downbeats: Vec::new(), bpm: 120.0, schema_version: SCHEMA_VERSION, revision: 1,
    };
    let model = BeatGridModel::try_from(raw)?;
    let source = BeatGridSnapshot::model(BeatGridId::allocate()?, BeatGridRevision::first(), &model, AssetAxis::new(rate, AssetExtent::Bounded(96_000)))?;
    let anchor = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 140.0 / 60.0, rate)?;
    let target = BeatGridSnapshot::session(BeatGridId::allocate()?, BeatGridRevision::first(), SessionEpoch::new(0), anchor, None);
    let alignment = BeatAlignment::new(MapPoint::new(source.stamp(), Beat::new(0.0)?), MapPoint::new(target.stamp(), Beat::new(0.0)?));
    let map = WarpMap::projected(source, target, alignment, WarpMapRevision::first())?;
    assert!(matches!(map.rate_at(SessionFrame::new(128)), BeatGridQuery::Resolved(r) if (r - 140.0 / 120.0).abs() < 1e-6));
    assert!((Pitch::HELD.step(PitchStep::Up).step(PitchStep::Up).factor(1.25) - 2.0_f64.powf(2.0 / 12.0)).abs() < 1e-12);
    Ok(())
}
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-warp) for ownership and dependency boundaries.
