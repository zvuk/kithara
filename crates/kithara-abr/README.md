<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-abr.svg)](https://crates.io/crates/kithara-abr)
[![docs.rs](https://docs.rs/kithara-abr/badge.svg)](https://docs.rs/kithara-abr)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-abr

Protocol-agnostic adaptive bitrate (ABR) for HLS and any other streaming source. `AbrController` offers auto (throughput-based) and manual modes, buffer-aware decisions, and configurable hysteresis to prevent oscillation.

## Usage

```rust
use kithara_abr::{
    Abr, AbrController, AbrMode, AbrSettings, AbrState, BandwidthSource, VariantDuration,
    VariantIndex, VariantInfo,
};
use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::Duration};

struct DemoPeer(CancelToken, Arc<AbrState>);

impl Abr for DemoPeer {
    fn cancel(&self) -> CancelToken { self.0.clone() }
    fn state(&self) -> Option<Arc<AbrState>> { Some(Arc::clone(&self.1)) }
    fn variants(&self) -> Vec<VariantInfo> {
        let d = VariantDuration::Total(Duration::from_secs(60));
        vec![
            VariantInfo { variant_index: VariantIndex::new(0), bandwidth_bps: Some(128_000), codecs: None, container: None, name: None, duration: d.clone() },
            VariantInfo { variant_index: VariantIndex::new(1), bandwidth_bps: Some(320_000), codecs: None, container: None, name: None, duration: d },
        ]
    }
}

fn main() {
    let scope = CancelScope::new(None);
    let settings = AbrSettings::builder().cancel(scope.token()).min_switch_interval(Duration::ZERO).min_buffer_for_up_switch(Duration::ZERO).build();
    let controller = AbrController::new(settings);
    let peer: Arc<dyn Abr> = Arc::new(DemoPeer(scope.token(), Arc::new(AbrState::new(AbrMode::Auto(None)))));
    let handle = controller.register(&peer);

    controller.record_bandwidth(handle.peer_id(), 100_000, Duration::from_millis(500), BandwidthSource::Network);
    assert_eq!(handle.peek_pending_decision().map(|d| d.target()), Some(VariantIndex::new(1)));
}
```

`AbrController::new` returns `Arc<Self>`. The controller is registered with multiple peers via `register(peer)`; dropping the returned `AbrHandle` unregisters the peer automatically.

Decisions run on the downloader's loop as peers make progress; the controller
spawns no task of its own.

## Key Types

<table>

<tr><th>Type</th><th>Kind</th><th>Role</th></tr>

<tr><td><code>AbrController</code></td><td>struct (Arc)</td><td>Main controller; owns the estimator and per-peer registry; emits ABR events</td></tr>

<tr><td><code>Abr</code></td><td>trait</td><td>Per-peer ABR capability surface (variants, progress, current variant, locks)</td></tr>

<tr><td><code>AbrHandle</code></td><td>struct</td><td>Drop-driven unregister handle returned by <code>AbrController::register</code></td></tr>

<tr><td><code>AbrState</code> / <code>AbrView</code></td><td>structs</td><td>Owned state of a peer's ABR context and the view passed to <code>evaluate()</code></td></tr>

<tr><td><code>AbrSettings</code></td><td>struct</td><td>Facade configuration: controller parent cancellation, hysteresis ratios, buffer thresholds, initial-throughput seed, min-switch interval</td></tr>

<tr><td><code>AbrMode</code></td><td>enum</td><td><code>Auto(Option&lt;variant_index&gt;)</code> or <code>Manual(variant_index)</code></td></tr>

<tr><td><code>VariantInfo</code></td><td>struct</td><td>Variant descriptor — <code>bandwidth_bps</code>, codec, container, name, …</td></tr>

<tr><td><code>AbrDecision</code></td><td>enum</td><td>Decision result — stay on the current variant or switch to a target variant with a reason</td></tr>

<tr><td><code>AbrReason</code></td><td>enum</td><td>Why the decision fired (UpSwitch, DownSwitch, MinInterval, NoEstimate, ManualOverride, …)</td></tr>

<tr><td><code>BandwidthSource</code></td><td>enum</td><td>Whether a sample came from a primary fetch or an on-demand range</td></tr>

<tr><td><code>AbrProgressSnapshot</code> / <code>VariantDuration</code></td><td>structs</td><td>Cross-crate event vocabulary</td></tr>

<tr><td><code>AbrPeerId</code></td><td>struct</td><td>Controller-owned peer id returned by registration</td></tr>

<tr><td><code>Estimator</code> / <code>ThroughputEstimator</code></td><td>trait / struct</td><td>Pluggable throughput estimation strategy (default: dual-track EWMA)</td></tr>

</table>

## Integration

Used by `kithara-hls` for variant selection. Fully independent of HLS specifics — can be used with any adaptive streaming protocol.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-abr) for detailed contracts, invariants, and internals.
