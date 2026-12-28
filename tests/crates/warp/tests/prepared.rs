use std::ops::ControlFlow;

use ::kithara::{
    signal::AudioChunk,
    warp::{WarpRenderError, WarpRenderer},
};
use assert_no_alloc::AllocDisabler;
use kithara_test_utils::{bufpool::TestPools, kithara};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

#[kithara::rtsan_forbid_blocking]
pub(super) fn render_prepared(
    renderer: &mut WarpRenderer<TestPools>,
    input: AudioChunk,
) -> ControlFlow<AudioChunk, Option<AudioChunk>> {
    renderer.render_quantum(input)
}

#[kithara::rtsan_forbid_blocking]
pub(super) fn drain_prepared(
    renderer: &mut WarpRenderer<TestPools>,
    frames: usize,
) -> Result<Option<AudioChunk>, WarpRenderError> {
    renderer.drain(frames)
}

#[kithara::rtsan_forbid_blocking]
pub(super) fn reset_prepared(renderer: &mut WarpRenderer<TestPools>) {
    renderer.reset();
}
