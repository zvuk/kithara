#[cfg(not(feature = "facade"))]
use kithara_test_utils::kithara;

#[kithara::flash(false)]
#[kithara::rtsan_forbid_blocking]
fn energy(samples: &[f32]) -> f32 {
    samples.iter().map(|sample| sample * sample).sum()
}

#[derive(Clone, Copy, ::kithara_test_utils::kithara::IntoProbeArg)]
struct BlockFrames(u64);

#[::kithara_test_utils::kithara::probe(frames)]
fn observe_block(frames: BlockFrames) -> u64 {
    ::kithara_test_utils::kithara::probe_event!(substep, frames);
    frames.0
}

fn main() {
    assert_eq!(energy(&[0.5, -0.5, 0.5, -0.5]), 1.0);
    ::kithara_test_utils::probe::register_probes();
    const OP: u64 = ::kithara_test_utils::probe::operation_id("instrumentation::callback_probe");
    ::kithara_test_utils::probe::fire_5(OP, 1, 1, 512, 48_000, 0x0002_0001);
    assert_eq!(observe_block(BlockFrames(512)), 512);
}
