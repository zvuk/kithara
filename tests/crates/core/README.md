# kithara-core-test-fixtures

This test-only package owns deterministic PCM vectors shared by low-level Kithara tests. Its fixtures cover ramps, silence, stereo pairs, and channel layouts without pulling the media fixture generator or encoded assets into core test builds.

Production crates may depend on it only from test targets. Add an input here when it represents a stable, reusable signal contract; keep scenario-specific data in the owning test package.

## Usage

A test hands a fixture to the signal code it exists for. `stereo_pair` is two
interleaved stereo frames, `[L0, R0, L1, R1]`:

```rust
use std::num::NonZeroU32;

use kithara_core_test_fixtures::stereo_pair;
use kithara_signal::{AudioSpec, FrameCount, InterleavedView};

let source = stereo_pair();
let spec = AudioSpec::new(2, NonZeroU32::new(48_000).expect("non-zero rate"));
let view = InterleavedView::new(&source, spec, FrameCount::new(2)).expect("two stereo frames");
assert_eq!(view.frames(), FrameCount::new(2));
assert_eq!(view.samples(), &[1.0, 3.0, 2.0, 6.0]);
```
