use std::panic::{AssertUnwindSafe, panic_any, resume_unwind};

use futures::FutureExt;
use kithara::{
    abr::AbrMode,
    assets::AssetStore,
    download::{Downloader, DownloaderConfig},
    net::NetOptions,
    platform::{CancelToken, tokio::runtime::Handle},
    play::{ResourceConfig, ResourceSrc},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, SegmentGateHandle, TestServerHelper, usdt_trace,
};
use kithara_test_utils::cancel_token;

use super::{fixture::*, *};
use crate::mix_tap::{ProgramPlan, run_withheld_windows};

/// A program moving `parameter` from `from` at the next withheld window to
/// `to` [`SEGMENT`] frames later, issued while the deck's input is still
/// withheld.
fn window_program(
    harness: &OfflinePlayer,
    parameter: DeckParameter,
    from: f64,
    to: f64,
) -> DeckProgram {
    let start = harness.host().position();
    let first = start + u64::try_from(FIRST).expect("first offset fits u64");
    let last = first + u64::try_from(SEGMENT).expect("segment fits u64");
    DeckProgram::new(
        parameter,
        vec![
            ParameterKnot::new(frame(first), from, CurveShape::LINEAR).expect("first knot"),
            ParameterKnot::new(frame(last), to, CurveShape::HOLD).expect("last knot"),
        ],
    )
    .expect("a window program")
}

/// A factory producing the effect a false-mode deck is built with in FX unit 0.
type EffectFactory = fn() -> Box<dyn DeckEffect>;

/// Build a false-mode starvation deck with `unit` in FX unit 0 open at its
/// route when present, and run the three withheld-segment windows, issuing a program on
/// whichever window `on_window` returns one for.
async fn false_mode(
    cancel_token: CancelToken,
    unit: Option<(EffectFactory, RouteKnob)>,
    on_window: impl FnMut(&OfflinePlayer, usize) -> Option<ProgramPlan>,
) {
    let server = TestServerHelper::new().await;
    let hls = server
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(8)
                .segment_duration_secs(2.0)
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("packaged audio source");
    let withheld = [1, 3, 5].map(|segment| {
        (
            segment,
            server.register_segment_gate(hls.token(), 0, segment),
        )
    });
    let harness = OfflinePlayer::with_fx_rack(
        unit.iter().map(|(effect, _)| test_slot(*effect)).collect(),
        OfflinePlayerOptions::builder()
            .block_on_underrun(false)
            .build(),
        44_100,
    )
    .await;
    let pools = harness.worker().pools().clone();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            cancel_token.child(),
        ))
        .runtime(Handle::current())
        .build(),
    );
    let config = ResourceConfig::for_src(ResourceSrc::Url(hls.master_url()))
        .downloader(downloader)
        .store(AssetStore::builder(pools).build())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let setup = async move |harness: &OfflinePlayer| {
        if let Some((_, route)) = unit {
            harness
                .with_queue(move |queue| queue.fx(When::Next, route_to(0, route)))
                .await
                .expect("the deck opens unit 0");
        }
    };
    run_withheld_windows(harness, config, &withheld, setup, on_window).await;
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn a_route_program_callback_returns_while_its_segment_gate_is_closed(
    cancel_token: CancelToken,
) {
    false_mode(
        cancel_token,
        Some((halving, RouteKnob::DEFAULT)),
        |harness, index| {
            if index != 0 {
                return None;
            }
            let parameter = DeckParameter::Fx {
                unit: 0,
                target: FxTarget::Route,
            };
            let program = window_program(harness, parameter, 0.0, 0.5);
            Some(ProgramPlan {
                program,
                parameter,
                endpoint: 0.5,
            })
        },
    )
    .await;
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn an_effect_parameter_program_callback_returns_while_its_segment_gate_is_closed(
    cancel_token: CancelToken,
) {
    false_mode(
        cancel_token,
        Some((tone, RouteKnob::MAX)),
        |harness, index| {
            if index != 0 {
                return None;
            }
            let parameter = DeckParameter::Fx {
                unit: 0,
                target: FxTarget::Param(0),
            };
            let program = window_program(harness, parameter, 1.0, 1.5);
            Some(ProgramPlan {
                program,
                parameter,
                endpoint: 1.5,
            })
        },
    )
    .await;
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn a_trim_program_callback_returns_while_its_segment_gate_is_closed(
    cancel_token: CancelToken,
) {
    false_mode(cancel_token, None, |harness, index| {
        if index != 0 {
            return None;
        }
        let parameter = DeckParameter::Trim;
        let program = window_program(harness, parameter, 1.0, 0.5);
        Some(ProgramPlan {
            program,
            parameter,
            endpoint: 0.5,
        })
    })
    .await;
}

struct ReleaseSegment(SegmentGateHandle);

impl Drop for ReleaseSegment {
    fn drop(&mut self) {
        self.0.release();
    }
}

async fn observe_pcm_wait(
    harness: OfflinePlayer,
    release: ReleaseSegment,
    holds: impl FnMut(&[usdt_trace::ProbeEvent]) -> bool,
) -> std::thread::Result<bool> {
    let gate = release.0.clone();
    let trace = usdt_trace::scope();
    let (observed, rendered) = {
        // Three seconds reaches past segment 0 into the withheld segment 1.
        let render = AssertUnwindSafe(harness.render(44_100 * 3)).catch_unwind();
        kithara::platform::tokio::pin!(render);
        let first = kithara::platform::tokio::select! {
            rendered = &mut render => Err(rendered),
            observed = AssertUnwindSafe(trace.wait_for(holds)).catch_unwind() => Ok(observed),
        };
        drop(release);
        match first {
            Ok(observed) => (observed.map(|()| true), render.await),
            Err(rendered) => (Ok(false), rendered),
        }
    };
    let truncated = usdt_trace::recorded().1;
    drop(trace);
    let closed = AssertUnwindSafe(harness.close()).catch_unwind().await;
    // Preserve a render panic if closing its failed owner also panics.
    let output = rendered.unwrap_or_else(|failure| resume_unwind(failure));
    closed.unwrap_or_else(|failure| resume_unwind(failure));
    assert_eq!(
        output.len(),
        44_100 * 3 * 2,
        "the released render joins fully"
    );
    assert!(
        gate.requested() > 0,
        "the observed PCM wait owns the withheld segment"
    );
    assert!(!truncated, "the observed wait trace is complete");
    observed
}

async fn blocked_control(
    cancel_token: CancelToken,
    holds: impl FnMut(&[usdt_trace::ProbeEvent]) -> bool,
) -> std::thread::Result<bool> {
    let server = TestServerHelper::new().await;
    let hls = server
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(8)
                .segment_duration_secs(2.0)
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("packaged audio source");
    let release = ReleaseSegment(server.register_segment_gate(hls.token(), 0, 1));
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .build(),
        44_100,
    )
    .await;
    let pools = harness.worker().pools().clone();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            cancel_token.child(),
        ))
        .runtime(Handle::current())
        .build(),
    );
    let config = ResourceConfig::for_src(ResourceSrc::Url(hls.master_url()))
        .downloader(downloader)
        .store(AssetStore::builder(pools).build())
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    harness.load_config(config).await;
    observe_pcm_wait(harness, release, holds).await
}

/// `Scope::wait_for` requires real time while the render owner is blocked.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Long))]
async fn blocked_underrun_observes_its_pcm_wait(cancel_token: CancelToken) {
    let observed = blocked_control(cancel_token, |events| {
        events.iter().any(|event| event.probe == "pcm_wait_started")
    })
    .await
    .unwrap_or_else(|failure| resume_unwind(failure));
    assert!(
        observed,
        "the blocked deck fires its PCM wait before render completes"
    );
}

/// An observer panic still releases input and joins the blocked render.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Long))]
async fn a_failed_pcm_wait_observer_still_releases_and_joins_render(cancel_token: CancelToken) {
    struct ObservationFailure;

    let observed = blocked_control(cancel_token, |events| {
        if events.iter().any(|event| event.probe == "pcm_wait_started") {
            panic_any(ObservationFailure);
        }
        false
    })
    .await
    .expect_err("the observer panics while render is blocked");
    assert!(
        observed.is::<ObservationFailure>(),
        "preserve the observer failure"
    );
}
