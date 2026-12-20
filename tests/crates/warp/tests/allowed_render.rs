//! Prepared-memory checks for the same admitted speed and keylock matrix.
//! Preparation, source allocation, and returned-buffer release stay outside
//! each checked call. Render, reset, and drain are separate `RTSan` entries.
//! The `render_context` binary supplies the allocation-checking allocator.
//! CI also needs this scoped route; `offline_harness` excludes this binary.
//! ```text
//! just test _rtsan "-p kithara-warp-tests --test render_context" "stretch-signalsmith" \
//!   admitted_render_reset_and_drain_use_prepared_memory
//! ```

use std::ops::ControlFlow;

use ::kithara::{
    signal::{AudioChunk, AudioChunkInfo, AudioSpec},
    warp::{Pitch, StretchKind, Warp, WarpConfig, WarpControls, WarpRenderError, WarpRenderer},
};
use kithara_test_utils::{
    bufpool::{TestPools, pools, sample_buffer},
    tracing::subscriber::{self, NoSubscriber},
};

use super::{assert_no_alloc, kithara, rate};

#[kithara::rtsan_forbid_blocking]
fn render_prepared(
    renderer: &mut WarpRenderer<TestPools>,
    input: AudioChunk,
) -> ControlFlow<AudioChunk, Option<AudioChunk>> {
    renderer.render_quantum(input)
}

#[kithara::rtsan_forbid_blocking]
fn drain_prepared(
    renderer: &mut WarpRenderer<TestPools>,
    frames: usize,
) -> Result<Option<AudioChunk>, WarpRenderError> {
    renderer.drain(frames)
}

#[kithara::rtsan_forbid_blocking]
fn reset_prepared(renderer: &mut WarpRenderer<TestPools>) {
    renderer.reset();
}

#[kithara::test(timeout(Long))]
#[case::signalsmith(StretchKind::Signalsmith; cfg(feature = "stretch-signalsmith"))]
#[case::glide(StretchKind::Glide)]
#[case::bungee(StretchKind::Bungee; cfg(all(not(android), not(all(target_os = "windows", target_env = "msvc")))))]
fn admitted_render_reset_and_drain_use_prepared_memory(#[case] backend: StretchKind) {
    let _detached = subscriber::set_default(NoSubscriber::default());
    let spec = AudioSpec::stereo(rate());
    for speed in [0.05, 0.8, 1.0, 1.25, 4.0] {
        for held in [false, true] {
            let pitch = if held { Pitch::HELD } else { Pitch::default() };
            let config = WarpConfig::builder()
                .backend(backend)
                .speed(speed)
                .controls(WarpControls::builder().pitch(pitch).build())
                .build();
            let pools = pools();
            let mut renderer = Warp::new((), &config).renderer(spec, pools.clone());
            renderer
                .prepare_engine_latency(spec)
                .expect("prepared engine");
            let meta = AudioChunkInfo {
                spec,
                ..Default::default()
            };
            let frames = renderer
                .prepare_source_window(meta, 65_536, 128)
                .expect("admitted source window")
                .get();
            let input = AudioChunk::new(
                AudioChunkInfo {
                    frames: u32::try_from(frames).expect("source frames"),
                    ..meta
                },
                sample_buffer(&pools, &vec![0.25; frames * 2]),
            );
            let output = assert_no_alloc(|| render_prepared(&mut renderer, input))
                .continue_value()
                .expect("prepared quantum")
                .expect("rendered PCM");
            assert!(output.frames() > 0 && output.frames() <= 128);
            drop(output);
            renderer.prepare(spec);
            assert!(
                assert_no_alloc(|| drain_prepared(&mut renderer, 0))
                    .expect("zero drain")
                    .is_none()
            );
            let tail =
                assert_no_alloc(|| drain_prepared(&mut renderer, 7)).expect("prepared drain");
            if let Some(output) = tail {
                assert!(output.frames() > 0 && output.frames() <= 7);
                drop(output);
            }
            assert_no_alloc(|| reset_prepared(&mut renderer));
            renderer.prepare(spec);
            assert!(
                assert_no_alloc(|| drain_prepared(&mut renderer, 7))
                    .expect("reset discards the tail")
                    .is_none()
            );
        }
    }
}
