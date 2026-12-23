use kithara_abr::{AbrMode, AbrReason, AbrState, VariantIndex};
use kithara_decode::{DecodeError, DecoderFactory as DecoderBuilder, GaplessInfo, GaplessMode};
use kithara_events::{DeferredBus, EventBus, EventReceiver, TryRecvError};
use kithara_platform::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, timeout},
    tokio::{
        runtime::Handle,
        sync::oneshot,
        task::{spawn_blocking_on, yield_now},
    },
};
use kithara_signal::AudioChunk;
use kithara_stream::{
    AudioCodec, ContainerFormat, MediaInfo, OutgoingDisposition, SourcePhase, VariantPromotion,
    VariantReaderPlan, VariantTransition, VariantTransitionId,
};
use kithara_test_fixtures::unit_fixtures::{RoutePcm, route_pcm};
use kithara_test_utils::kithara;

use super::rebuild::{
    PreparationWake, RouteFixture, RouteSignalDecoder, TestDecoder, gate_incoming_factory,
    media_info, produced_data, route_signal_source, route_signal_source_with_finite_incoming,
    route_signal_source_with_finite_sides, route_signal_source_with_gapless,
    route_signal_source_with_gapless_eof, route_signal_source_with_gaps, spec,
    wait_for_promotion_attempt,
};
use crate::{
    DecoderChangeCause, DecoderEvent, consts,
    pipeline::{
        decode::{DecoderGeneration, core::DecoderFactory, transition::OutgoingFrontier},
        source::core::OwnerPhase,
        track::TrackStep,
    },
    traits::AudioSource,
};

pub(super) fn incoming_plan() -> VariantReaderPlan {
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    request_incoming_plan(&abr)
}

fn incoming_plan_at(frame: u64) -> VariantReaderPlan {
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    request_incoming_plan_at(
        &abr,
        spec(consts::SAMPLE_RATE)
            .duration_for(frame)
            .expect("incoming fixture landing fits Duration"),
    )
}

fn abandoned_incoming_plan_at(frame: u64) -> VariantReaderPlan {
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    request_incoming_plan_with_disposition(
        &abr,
        spec(consts::SAMPLE_RATE)
            .duration_for(frame)
            .expect("abandoned fixture landing fits Duration"),
        OutgoingDisposition::Abandoned,
    )
}

fn successive_incoming_plans() -> (VariantReaderPlan, VariantReaderPlan) {
    let abr = AbrState::new(AbrMode::Auto(Some(VariantIndex::new(0))));
    let first = request_incoming_plan(&abr);
    assert!(
        abr.abort_pending(first.transition().id().abr_ticket()),
        "first transition fixture must release its exact ABR ticket"
    );
    let second = request_incoming_plan(&abr);
    (first, second)
}

fn request_incoming_plan(abr: &AbrState) -> VariantReaderPlan {
    request_incoming_plan_at(abr, Duration::ZERO)
}

fn request_incoming_plan_at(abr: &AbrState, landing: Duration) -> VariantReaderPlan {
    request_incoming_plan_with_disposition(abr, landing, OutgoingDisposition::Retained)
}

fn request_incoming_plan_with_disposition(
    abr: &AbrState,
    landing: Duration,
    disposition: OutgoingDisposition,
) -> VariantReaderPlan {
    abr.request_target(VariantIndex::new(1), AbrReason::ManualOverride);
    let claim = abr
        .claim_pending_decision(VariantIndex::new(0))
        .expect("exact transition fixture requires a pending ABR claim");
    let transition = VariantTransition::new(
        VariantTransitionId::new(claim.ticket()),
        VariantIndex::new(0),
        VariantIndex::new(1),
    )
    .with_outgoing_disposition(disposition);
    VariantReaderPlan::new(transition, media_info(1), landing)
}

fn assert_route_signal(chunk: &AudioChunk, expected_offset: u64) {
    assert_eq!(chunk.meta.frame_offset, expected_offset);
    for (frame, samples) in chunk.samples.as_chunks::<2>().0.iter().enumerate() {
        let absolute = expected_offset.saturating_add(u64::try_from(frame).unwrap_or(u64::MAX));
        let absolute_f64 = num_traits::cast::ToPrimitive::to_f64(&absolute).unwrap_or(f64::MAX);
        let time = absolute_f64 / f64::from(consts::SAMPLE_RATE);
        let expected = (time * 440.0 * std::f64::consts::TAU).sin() * 0.25;
        let expected = num_traits::cast::ToPrimitive::to_f32(&expected).unwrap_or(0.0);
        assert_eq!(samples[0].to_bits(), expected.to_bits());
        assert_eq!(samples[1].to_bits(), expected.to_bits());
    }
}

/// Waits for the build, not for a number of yields: on a real clock the build
/// takes milliseconds while sixty-four yields take microseconds.
#[kithara::hang_watchdog]
pub(in crate::pipeline::source) async fn wait_for_incoming_priming(
    fixture: &mut RouteFixture,
    transition: VariantTransition,
) {
    loop {
        yield_now().await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if fixture.source.decode.incoming_is_priming(transition) {
            return;
        }
        hang_tick!();
    }
}

/// Settle on whichever way the transition resolved, so the oracle reads the verdict and never a
/// tick count. A switch that neither promotes nor aborts is itself the failure the watchdog names.
#[kithara::hang_watchdog]
pub(in crate::pipeline::source) async fn wait_for_transition_settled(fixture: &mut RouteFixture) {
    loop {
        yield_now().await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if fixture.control.promote_calls() != 0 || fixture.control.aborted_transition().is_some() {
            return;
        }
        hang_tick!();
    }
}

#[kithara::hang_watchdog]
async fn wait_for_abandoned_incoming_progress(
    fixture: &mut RouteFixture,
    transition: VariantTransition,
) {
    loop {
        yield_now().await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if fixture.control.promote_calls() != 0
            || fixture.source.decode.incoming_is_priming(transition)
        {
            return;
        }
        hang_tick!();
    }
}

fn watch_variant_events(fixture: &mut RouteFixture) -> EventReceiver<DecoderEvent> {
    let bus = EventBus::new(16);
    let events = bus.subscribe();
    fixture.source.emit = Arc::new(DeferredBus::new(bus, 16));
    events
}

fn assert_no_variant_event(events: &mut EventReceiver<DecoderEvent>) {
    loop {
        match events.try_recv() {
            Ok(event) => assert!(!matches!(
                event.event,
                DecoderEvent::DecoderChanged {
                    variant: Some(1),
                    ..
                }
            )),
            Err(TryRecvError::Empty) => break,
            Err(error) => panic!("variant event observation failed: {error}"),
        }
    }
}

#[kithara::hang_watchdog]
pub(in crate::pipeline::source) async fn wait_for_retired_decoder(
    drops: &Arc<Mutex<Vec<u64>>>,
    id: u64,
) {
    while !drops.lock().contains(&id) {
        yield_now().await;
        hang_tick!();
    }
}

#[kithara::test(tokio)]
async fn eof_transition_retires_staged_incoming_and_aborts_variant(route_pcm: RoutePcm) {
    for building in [false, true] {
        let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
        let mut events = watch_variant_events(&mut fixture);
        let plan = incoming_plan();
        let transition = plan.transition();
        fixture.control.set_exact_plan(plan);
        fixture.control.set_exact_reader_ready();
        let mut gate = building.then(|| gate_incoming_factory(&mut fixture.source));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if let Some(gate) = &mut gate {
            gate.wait_entered().await;
        } else {
            wait_for_incoming_priming(&mut fixture, transition).await;
        }
        let pending = fixture.source.decode.incoming_transition();
        let initially_aborted = fixture.control.aborted_transition();
        let initially_retired = fixture.drops.lock().clone();
        fixture.source.phase = OwnerPhase::AtEof;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        drop(gate);
        wait_for_retired_decoder(&fixture.drops, 99).await;

        assert_eq!(pending, Some(transition));
        assert_eq!(initially_aborted, None);
        assert!(initially_retired.is_empty());
        assert!(matches!(fixture.source.phase, OwnerPhase::AtEof));
        assert!(fixture.source.decode.incoming_transition().is_none());
        assert_eq!(fixture.control.aborted_transition(), Some(transition));
        assert_eq!(fixture.drops.lock().as_slice(), &[99]);
        assert_eq!(fixture.control.promote_calls(), 0);
        assert_no_variant_event(&mut events);
    }
}

#[kithara::test(tokio)]
async fn an_applied_seek_retires_the_incoming_its_epoch_superseded(route_pcm: RoutePcm) {
    for building in [false, true] {
        let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
        let mut events = watch_variant_events(&mut fixture);
        let plan = incoming_plan();
        let transition = plan.transition();
        fixture.control.set_exact_plan(plan);
        fixture.control.set_exact_reader_ready();
        let mut gate = building.then(|| gate_incoming_factory(&mut fixture.source));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if let Some(gate) = &mut gate {
            gate.wait_entered().await;
        } else {
            wait_for_incoming_priming(&mut fixture, transition).await;
        }
        let pending = fixture.source.decode.incoming_transition();
        let target = Duration::from_secs(1);
        let outcome = fixture.source.seek(target);
        drop(gate);
        wait_for_retired_decoder(&fixture.drops, 99).await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();

        assert_eq!(pending, Some(transition));
        assert!(
            matches!(outcome, Ok(crate::SeekOutcome::Landed { landed_at, .. }) if landed_at == target)
        );
        assert!(matches!(fixture.source.phase, OwnerPhase::Decoding));
        assert!(fixture.source.decode.incoming_transition().is_none());
        assert!(!fixture.source.decode.transition_holds_output());
        assert_eq!(fixture.control.aborted_transition(), Some(transition));
        assert_eq!(fixture.drops.lock().as_slice(), &[99]);
        assert_eq!(fixture.control.promote_calls(), 0);
        assert_no_variant_event(&mut events);
    }
}

#[kithara::test(tokio)]
async fn a_preempting_seek_retires_the_incoming_it_leaves_without_a_join(route_pcm: RoutePcm) {
    for past_eof in [false, true] {
        let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
        let first = fixture.source.step_track();
        let mut events = watch_variant_events(&mut fixture);
        let plan = incoming_plan();
        let transition = plan.transition();
        fixture.control.set_exact_plan(plan);
        fixture.control.set_exact_reader_ready();
        let mut gate = gate_incoming_factory(&mut fixture.source);
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        gate.wait_entered().await;
        let pending = fixture.source.decode.incoming_transition();
        let initially_retired = fixture.drops.lock().clone();
        let target = Duration::from_secs(if past_eof { 60 } else { 1 });
        fixture
            .source
            .playhead
            .set_duration(Some(Duration::from_secs(60)));
        let outcome = fixture.source.seek(target);
        gate.release();
        wait_for_retired_decoder(&fixture.drops, 99).await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();

        assert!(matches!(first, TrackStep::Produced(_)));
        assert_eq!(pending, Some(transition));
        assert!(initially_retired.is_empty());
        if past_eof {
            assert!(matches!(outcome, Ok(crate::SeekOutcome::PastEof { .. })));
            assert!(matches!(fixture.source.phase, OwnerPhase::AtEof));
        } else {
            assert!(
                matches!(outcome, Ok(crate::SeekOutcome::Landed { landed_at, .. }) if landed_at == target)
            );
            assert!(matches!(fixture.source.phase, OwnerPhase::Decoding));
        }
        assert!(fixture.source.decode.incoming_transition().is_none());
        assert!(!fixture.source.decode.transition_holds_output());
        assert_eq!(fixture.control.aborted_transition(), Some(transition));
        assert_eq!(fixture.drops.lock().as_slice(), &[99]);
        assert_eq!(fixture.control.promote_calls(), 0);
        assert_no_variant_event(&mut events);
    }
}

#[kithara::test(tokio)]
async fn failed_source_removal_retires_staged_incoming_and_aborts_variant(route_pcm: RoutePcm) {
    for (building, cancel_before_drop) in [(false, false), (true, false), (true, true)] {
        let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
        let mut events = watch_variant_events(&mut fixture);
        let plan = incoming_plan();
        let transition = plan.transition();
        fixture.control.set_exact_plan(plan);
        fixture.control.set_exact_reader_ready();
        let mut gate = building.then(|| gate_incoming_factory(&mut fixture.source));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if let Some(gate) = &mut gate {
            gate.wait_entered().await;
        } else {
            wait_for_incoming_priming(&mut fixture, transition).await;
        }
        let pending = fixture.source.decode.incoming_transition();
        let initially_aborted = fixture.control.aborted_transition();
        let initially_retired = fixture.drops.lock().clone();
        let failed = if cancel_before_drop {
            *fixture.phase.lock() = SourcePhase::Cancelled;
            Some(fixture.source.step_track())
        } else {
            fixture.source.phase = OwnerPhase::Failed {
                failure: crate::TrackFailureKind::SourceCancelled,
                error: None,
            };
            None
        };
        let aborted_before_drop = fixture.control.aborted_transition();
        let control = fixture.control.clone();
        let drops = fixture.drops.clone();
        let emit = fixture.source.emit.clone();
        drop(fixture.source);
        drop(gate);
        wait_for_retired_decoder(&drops, 99).await;

        assert_eq!(pending, Some(transition));
        assert_eq!(initially_aborted, None);
        assert!(initially_retired.is_empty());
        if cancel_before_drop {
            assert!(matches!(
                failed,
                Some(TrackStep::Failed(crate::TrackFailureKind::SourceCancelled))
            ));
            assert_eq!(aborted_before_drop, Some(transition));
        }
        assert_eq!(control.aborted_transition(), Some(transition));
        assert_eq!(
            drops.lock().as_slice(),
            if building { &[1, 99] } else { &[99, 1] }
        );
        assert_eq!(control.promote_calls(), 0);
        assert_no_variant_event(&mut events);
        drop(emit);
    }
}

#[kithara::test(tokio)]
async fn exact_incoming_reader_pending_keeps_outgoing_pcm_running(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    fixture.control.set_exact_plan(incoming_plan());

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    let TrackStep::Produced(fetch) = fixture.source.step_track() else {
        panic!("outgoing must keep producing while the incoming reader is preparing");
    };
    let chunk = produced_data(fetch);
    assert!(!chunk.samples.is_empty());
    assert_eq!(chunk.meta.frame_offset, 0);
    assert_eq!(fixture.control.plan_calls(), 1);
    assert_eq!(fixture.control.prepare_calls(), 1);
    assert_eq!(fixture.control.take_calls(), 1);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
    assert!(matches!(fixture.source.phase, OwnerPhase::Decoding));
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn exact_incoming_build_pending_keeps_outgoing_pcm_running(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    fixture.source.emit = Arc::new(DeferredBus::new(bus, 16));
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    let (prime_entered, prime_entry) = oneshot::channel();
    let (prime_release, prime_released) = mpsc::channel::<()>();
    let mut prime_release = Some(prime_release);
    let prime_gate = Mutex::new(Some((prime_entered, prime_released)));
    let factory_pcm = route_pcm.clone();
    let factory_pools = fixture.pools.clone();
    let factory_drops = fixture.drops.clone();
    fixture.source.factory = DecoderFactory::new(
        move |_, _, rate| {
            let mut decoder = RouteSignalDecoder::new(
                &factory_pcm,
                99,
                rate.map_or(consts::SAMPLE_RATE, std::num::NonZeroU32::get),
                None,
                None,
                factory_drops.clone(),
                factory_pools.clone(),
            );
            decoder.prime_gate = prime_gate.lock().take();
            Ok(Box::new(decoder))
        },
        None,
    );
    let factory = fixture.source.factory.clone();
    let (entered, entry) = oneshot::channel();
    let entered = Mutex::new(Some(entered));
    let (release, released) = mpsc::channel::<()>();
    let released = Mutex::new(released);
    fixture.source.factory = DecoderFactory::new(
        move |reader, media, rate| {
            if let Some(entered) = entered.lock().take() {
                let _ = entered.send(());
            }
            let _ = released.lock().recv();
            factory.create(reader, media, rate)
        },
        None,
    );
    let runtime = Handle::try_current().expect("source test must run in its runtime");
    let mut owner = spawn_blocking_on(&runtime, move || {
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        let step = (0..64).find_map(|_| match fixture.source.step_track() {
            TrackStep::StateChanged => None,
            step => Some(step),
        });
        let pending = !fixture.source.decode.incoming_is_priming(transition);
        let active_variant = fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index);
        let promoted = fixture.control.promote_calls();
        let calls = (
            fixture.control.plan_calls(),
            fixture.control.prepare_calls(),
            fixture.control.take_calls(),
        );
        (fixture, step, pending, active_variant, promoted, calls)
    });
    let entered = timeout(Duration::from_secs(1), entry).await;
    let observed = timeout(Duration::from_secs(1), &mut owner).await;
    let produced_before_release = observed.is_ok();
    let mut changed_before_release = false;
    let event_receipt = loop {
        match events.try_recv() {
            Ok(event) => {
                changed_before_release |= matches!(
                    event.event,
                    DecoderEvent::DecoderChanged {
                        variant: Some(1),
                        ..
                    }
                );
            }
            Err(TryRecvError::Empty) => break Ok(()),
            Err(error) => break Err(error),
        }
    };

    // Release and join before any assertion so the synchronous regression cannot strand a worker.
    drop(release);
    if observed.is_err() {
        drop(prime_release.take());
    }
    let (mut fixture, step, pending, active_variant, promoted, calls) = match observed {
        Ok(result) => result.expect("outgoing owner must return its fixture"),
        Err(_) => owner.await.expect("released outgoing owner must finish"),
    };

    assert!(
        matches!(entered, Ok(Ok(()))),
        "incoming factory must actually enter"
    );
    assert!(
        produced_before_release,
        "outgoing owner must produce before the incoming factory is released"
    );
    let Some(TrackStep::Produced(fetch)) = step else {
        panic!("outgoing must keep producing while the incoming decoder is building");
    };
    let chunk = produced_data(fetch);
    assert!(!chunk.samples.is_empty());
    assert_route_signal(&chunk, 0);
    assert!(pending, "the observed PCM must precede incoming priming");
    assert_eq!(calls, (1, 1, 1));
    assert_eq!(active_variant, Some(0));
    assert_eq!(promoted, 0);
    assert!(
        event_receipt.is_ok(),
        "event observation failed: {event_receipt:?}"
    );
    assert!(!changed_before_release);
    assert!(matches!(fixture.source.phase, OwnerPhase::Decoding));
    let prime_entered = timeout(Duration::from_secs(1), prime_entry).await;
    let mut owner = spawn_blocking_on(&runtime, move || {
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        let second = (0..64).find_map(|_| match fixture.source.step_track() {
            TrackStep::StateChanged => None,
            step => Some(step),
        });
        let frontier = fixture.source.decode.incoming_frontier();
        let promoted = fixture.control.promote_calls();
        (fixture, second, frontier, promoted)
    });
    let observed = timeout(Duration::from_secs(1), &mut owner).await;
    let produced_before_prime_release = observed.is_ok();
    drop(prime_release.take());
    let (mut fixture, second, frontier_before_media, promoted_before_media) = match observed {
        Ok(result) => result.expect("outgoing owner must return while incoming priming is blocked"),
        Err(_) => owner.await.expect("released outgoing owner must finish"),
    };

    assert!(
        matches!(prime_entered, Ok(Ok(()))),
        "incoming PCM preparation must actually enter"
    );
    assert!(
        produced_before_prime_release,
        "outgoing PCM must be produced while incoming PCM preparation is blocked"
    );
    let Some(TrackStep::Produced(fetch)) = second else {
        panic!("outgoing must keep producing after construction while incoming PCM is pending");
    };
    let chunk = produced_data(fetch);
    assert_eq!(chunk.frames(), consts::ROUTE_CHUNK_FRAMES);
    assert_eq!(chunk.samples.len(), consts::ROUTE_CHUNK_FRAMES * 2);
    assert_route_signal(&chunk, consts::ROUTE_CHUNK_FRAMES as u64);
    assert_eq!(frontier_before_media, Some(OutgoingFrontier::Awaiting));
    assert_eq!(promoted_before_media, 0);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
    assert_no_variant_event(&mut events);

    fixture.control.set_promotion(VariantPromotion::Promoted);
    let mut expected_offset = 2 * consts::ROUTE_CHUNK_FRAMES as u64;
    loop {
        hang_tick!();
        yield_now().await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        if fixture.control.promote_calls() != 0 {
            break;
        }
        assert_eq!(
            fixture.source.decode.incoming_transition(),
            Some(transition),
            "released incoming must remain live until its promotion"
        );
        if !fixture.source.decode.incoming_is_priming(transition) {
            preparation_wake.notified().await;
            continue;
        }
        match fixture.source.step_track() {
            TrackStep::Produced(fetch) => {
                let chunk = produced_data(fetch);
                assert_route_signal(&chunk, expected_offset);
                expected_offset = expected_offset.saturating_add(u64::from(chunk.meta.frames));
            }
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            _ => panic!("released incoming must complete its normal promotion"),
        }
    }
    assert_eq!(fixture.control.promote_calls(), 1);
    assert_eq!(fixture.control.aborted_transition(), None);
    assert!(fixture.source.decode.incoming_transition().is_none());
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
    let incoming = (0..64).find_map(|_| match fixture.source.step_track() {
        TrackStep::StateChanged => None,
        step => Some(step),
    });
    let Some(TrackStep::Produced(fetch)) = incoming else {
        panic!("promoted incoming must emit real PCM");
    };
    let chunk = produced_data(fetch);
    assert!(chunk.frames() > 0);
    assert_route_signal(&chunk, expected_offset);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(fixture.control.promote_calls(), 1);
}

#[kithara::test(tokio)]
async fn raw_decode_head_is_independent_of_downstream_frame_shape(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;

    let TrackStep::Produced(first) = fixture.source.step_track() else {
        panic!("raw source must produce its first chunk");
    };
    let _ = produced_data(first);
    let TrackStep::Produced(second) = fixture.source.step_track() else {
        panic!("raw source must produce its second chunk");
    };
    let mut transformed = produced_data(second);
    transformed.meta.frames /= 2;
    let samples = usize::try_from(transformed.meta.frames)
        .unwrap_or(usize::MAX)
        .saturating_mul(usize::from(transformed.meta.spec.channels()));
    transformed.samples.truncate(samples);

    let raw_head = fixture
        .source
        .resume
        .decode_head()
        .expect("raw decode must advance the sole resume cursor");
    let transformed_end = transformed
        .meta
        .frame_offset
        .saturating_add(u64::from(transformed.meta.frames));
    let raw_frames =
        u64::try_from(consts::ROUTE_CHUNK_FRAMES.saturating_mul(2)).unwrap_or(u64::MAX);

    assert_eq!(raw_head, (raw_frames, consts::SAMPLE_RATE));
    assert_ne!(raw_head.0, transformed_end);
    assert_eq!(
        fixture.source.decode.landing_for(OutgoingFrontier::Exact {
            frame: raw_head.0,
            rate: raw_head.1,
        }),
        Some(
            spec(consts::SAMPLE_RATE)
                .duration_for(raw_frames)
                .expect("raw fixture landing fits Duration"),
        )
    );
}

#[kithara::test(tokio)]
async fn raw_decode_head_ignores_pcm_held_back_by_gapless_trimming(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source_with_gapless(
        &route_pcm,
        consts::SAMPLE_RATE,
        GaplessInfo::new(
            0,
            u64::try_from(consts::ROUTE_CHUNK_FRAMES.saturating_mul(2)).unwrap_or(u64::MAX),
        ),
    )
    .await;

    for _ in 0..2 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(fetch) = fixture.source.step_track() else {
        panic!("gapless trimming must eventually release its first raw output chunk");
    };
    let output = produced_data(fetch);
    let raw_head = fixture
        .source
        .resume
        .decode_head()
        .expect("released post-gapless PCM must advance the resume cursor");
    let emitted_end = output
        .meta
        .frame_offset
        .saturating_add(u64::from(output.meta.frames));

    assert_eq!(raw_head, (emitted_end, consts::SAMPLE_RATE));
}

#[kithara::test(tokio)]
async fn incoming_completion_never_replaces_active_before_staged_pcm(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    assert_eq!(fixture.control.promote_calls(), 0);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(fetch) = fixture.source.step_track() else {
        panic!("outgoing must remain authoritative while incoming PCM is staged");
    };
    let chunk = produced_data(fetch);
    assert_eq!(chunk.meta.frame_offset, 0);
    assert_eq!(fixture.control.promote_calls(), 0);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
}

#[kithara::test(tokio)]
async fn same_spec_priming_retains_the_full_join_after_the_emitted_frontier(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(fetch) = fixture.source.step_track() else {
        panic!("outgoing must emit while the same-spec incoming generation is priming");
    };
    let chunk = produced_data(fetch);
    let frontier = chunk
        .meta
        .frame_offset
        .saturating_add(u64::from(chunk.meta.frames));
    let join_frames = u64::try_from(
        spec(consts::SAMPLE_RATE)
            .frames_for(Duration::from_millis(40))
            .expect("join fixture duration fits frame count")
            .get(),
    )
    .unwrap_or(u64::MAX);
    let (retained_first, retained_end, retained_spec) = fixture
        .source
        .decode
        .active()
        .staged_span()
        .expect("same-spec priming must retain real outgoing PCM");

    assert_eq!(retained_spec.sample_rate.get(), consts::SAMPLE_RATE);
    assert!(retained_first <= frontier);
    assert!(
        retained_end >= frontier.saturating_add(join_frames),
        "retained outgoing span {retained_first}..{retained_end} does not cover the full join after \
         frontier {frontier}"
    );
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn exact_primed_generation_promotes_once_at_outgoing_frontier(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(outgoing) = fixture.source.step_track() else {
        panic!("outgoing must remain authoritative while incoming PCM is first staged");
    };
    assert_eq!(produced_data(outgoing).meta.frame_offset, 0);
    assert_eq!(fixture.control.promote_calls(), 0);

    let frontier = fixture.source.resume.decode_head();
    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;

    assert_eq!(fixture.control.promote_calls(), 1);
    assert_eq!(
        fixture.source.resume.decode_head(),
        frontier,
        "deferred promotion must not require the consumer to advance the outgoing frontier"
    );
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
    let chunk_frames = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    let mut expected_offset = chunk_frames;
    let mut post_cut_frames = 0usize;
    while post_cut_frames < 1_024 {
        hang_tick!();
        let TrackStep::Produced(incoming) = fixture.source.step_track() else {
            panic!("promoted incoming must keep emitting its staged PCM");
        };
        let incoming = produced_data(incoming);
        assert_route_signal(&incoming, expected_offset);
        expected_offset = expected_offset.saturating_add(u64::from(incoming.meta.frames));
        post_cut_frames = post_cut_frames.saturating_add(incoming.frames());
        if incoming.frames() != 0 {
            hang_reset!();
        }
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        assert_eq!(fixture.control.promote_calls(), 1);
    }
    assert!(post_cut_frames >= 1_024);
}

#[kithara::test(tokio)]
async fn incoming_promotion_discards_an_unavailable_outgoing_input_wait(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(outgoing) = fixture.source.step_track() else {
        panic!("outgoing must reach its promotion frontier");
    };
    assert_eq!(produced_data(outgoing).meta.frame_offset, 0);
    assert_eq!(fixture.control.promote_calls(), 0);
    *fixture.phase.lock() = SourcePhase::Waiting;
    fixture.source.waiting_for_source = true;

    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;

    assert_eq!(fixture.control.promote_calls(), 1);
    assert!(
        matches!(fixture.source.phase, OwnerPhase::Decoding) && !fixture.source.waiting_for_source,
        "incoming promotion must retire outgoing wait authority"
    );
    fixture.control.set_media_info(media_info(1));
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
    assert_eq!(*fixture.phase.lock(), SourcePhase::Waiting);
    let TrackStep::Produced(incoming) = fixture.source.step_track() else {
        panic!("incoming retained PCM must be admitted with outgoing bytes unavailable");
    };
    let incoming = produced_data(incoming);
    assert_route_signal(&incoming, consts::ROUTE_CHUNK_FRAMES as u64);
    assert!(incoming.frames() > 0);
    assert_eq!(fixture.control.promote_calls(), 1);
}

#[kithara::test(tokio)]
async fn retained_reader_plan_keeps_promotion_cut_open_before_decoder_build(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let TrackStep::Produced(first_outgoing) = fixture.source.step_track() else {
        panic!("the active decoder must establish an exact production frontier");
    };
    assert_eq!(produced_data(first_outgoing).meta.frame_offset, 0);
    let cut = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    let plan = incoming_plan_at(cut);
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert!(fixture.source.decode.incoming_is_preparing(transition));
    assert_eq!(
        fixture.control.landing(),
        Some(
            spec(consts::SAMPLE_RATE)
                .duration_for(cut)
                .expect("retained fixture landing fits Duration"),
        )
    );
    assert_eq!(
        fixture.source.decode.incoming_frontier(),
        Some(OutgoingFrontier::Awaiting)
    );
    let TrackStep::Produced(next_outgoing) = fixture.source.step_track() else {
        panic!("the active decoder must keep producing until the incoming cut is latched");
    };
    assert_eq!(produced_data(next_outgoing).meta.frame_offset, cut);
    assert_eq!(
        fixture.source.resume.decode_head(),
        Some((cut.saturating_mul(2), consts::SAMPLE_RATE))
    );
    assert!(fixture.source.decode.active().staged_span().is_none());
}

#[kithara::test(tokio)]
async fn finite_incoming_latches_cut_while_outgoing_fills_the_join_tail(route_pcm: RoutePcm) {
    const INCOMING_CHUNKS: usize = 8;

    let mut fixture =
        route_signal_source_with_finite_incoming(&route_pcm, consts::SAMPLE_RATE, INCOMING_CHUNKS)
            .await;
    let TrackStep::Produced(first_outgoing) = fixture.source.step_track() else {
        panic!("the active decoder must establish an exact production frontier");
    };
    assert_eq!(produced_data(first_outgoing).meta.frame_offset, 0);
    assert!(fixture.source.decode.active().staged_span().is_none());
    let cut = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    let spec = spec(consts::SAMPLE_RATE);
    let incoming_first = u64::try_from(
        spec.frames_for(
            spec.duration_for(cut)
                .expect("finite fixture cut fits Duration"),
        )
        .expect("finite fixture landing fits frame count")
        .get(),
    )
    .unwrap_or(u64::MAX);
    assert_eq!(incoming_first, 255);
    assert!(incoming_first < cut);
    let plan = incoming_plan_at(cut);
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    let staged = fixture
        .source
        .decode
        .incoming_staged_span()
        .expect("seven incoming chunks must cover the join at the exact cut");
    assert_eq!(staged.0, cut);
    assert_eq!(staged.1, incoming_first.saturating_add(1_792));
    assert!(fixture.source.decode.incoming_is_priming(transition));
    assert_eq!(fixture.control.promote_calls(), 0);
    assert_eq!(fixture.control.aborted_transition(), None);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert_eq!(fixture.source.decode.incoming_staged_span(), Some(staged));
    assert!(fixture.source.decode.incoming_is_priming(transition));
    assert!(fixture.source.decode.active().staged_span().is_none());
    assert_eq!(fixture.control.promote_calls(), 0);
    assert_eq!(fixture.control.aborted_transition(), None);

    for _ in 0..6 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Blocked(_) = fixture.source.step_track() else {
        panic!("outgoing publication must stop at the latched cut while its join tail fills");
    };
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .staged_span()
            .map(|span| (span.0, span.1)),
        Some((256, 2_048))
    );
    assert_eq!(
        fixture.source.resume.decode_head(),
        Some((cut, consts::SAMPLE_RATE))
    );

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert_eq!(fixture.control.promote_calls(), 1);
    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
}

/// A variant switch outlives the gap between the two sides reporting that they ran out.
///
/// The plan pins the incoming landing at the current decode head. That head
/// keeps moving while the reader is fetched. Both variants end on the same
/// frame. A late incoming stages up to the frontier and reports EOF first;
/// the outgoing reports EOF on its next decode. Abandoning the switch in that
/// window discards a listener click.
#[kithara::test(tokio)]
async fn an_incoming_finishing_on_the_frontier_outlives_the_exhaustion_gap(route_pcm: RoutePcm) {
    const TOTAL_CHUNKS: usize = 8;
    const LANDING_CHUNKS: usize = 4;

    let mut fixture = route_signal_source_with_finite_sides(
        &route_pcm,
        consts::SAMPLE_RATE,
        TOTAL_CHUNKS,
        TOTAL_CHUNKS,
    )
    .await;
    for _ in 0..LANDING_CHUNKS {
        let TrackStep::Produced(_) = fixture.source.step_track() else {
            panic!("the outgoing must publish up to the landing the plan pins");
        };
    }
    let landing =
        u64::try_from(LANDING_CHUNKS * consts::ROUTE_CHUNK_FRAMES).expect("landing fits u64");
    assert_eq!(
        fixture.source.resume.decode_head(),
        Some((landing, consts::SAMPLE_RATE))
    );

    fixture.control.set_exact_plan(incoming_plan_at(landing));
    fixture.control.set_promotion(VariantPromotion::Promoted);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    for _ in LANDING_CHUNKS..TOTAL_CHUNKS {
        let TrackStep::Produced(_) = fixture.source.step_track() else {
            panic!("the outgoing must reach its last frame before the incoming is let in");
        };
    }
    let frontier =
        u64::try_from(TOTAL_CHUNKS * consts::ROUTE_CHUNK_FRAMES).expect("fixture media fits u64");
    assert_eq!(
        fixture.source.resume.decode_head(),
        Some((frontier, consts::SAMPLE_RATE))
    );

    fixture.control.set_exact_reader_ready();
    wait_for_transition_settled(&mut fixture).await;

    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(fixture.control.promote_calls(), 1);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
}

#[kithara::test(tokio)]
async fn live_same_spec_promotion_arms_the_crossfade_ramp(route_pcm: RoutePcm) {
    const INCOMING_CHUNKS: usize = 8;

    let mut fixture =
        route_signal_source_with_finite_incoming(&route_pcm, consts::SAMPLE_RATE, INCOMING_CHUNKS)
            .await;
    let TrackStep::Produced(_) = fixture.source.step_track() else {
        panic!("the active decoder must establish an exact production frontier");
    };
    let cut = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    let plan = incoming_plan_at(cut);
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    for _ in 0..6 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Blocked(_) = fixture.source.step_track() else {
        panic!("outgoing publication must stop at the latched cut while its join tail fills");
    };
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(fixture.control.promote_calls(), 1);

    assert!(
        !fixture.source.decode.blender_is_steady(),
        "a live same-spec promotion must commit through the blender join ramp"
    );
}

#[kithara::test(tokio)]
#[case::matching_frontier(false)]
#[case::stale_landing(true)]
async fn abandoned_incoming_hard_cuts_without_outgoing_join_pcm(
    route_pcm: RoutePcm,
    #[case] stale_landing: bool,
) {
    const INCOMING_CHUNKS: usize = 5;

    let mut fixture =
        route_signal_source_with_finite_incoming(&route_pcm, consts::SAMPLE_RATE, INCOMING_CHUNKS)
            .await;
    let TrackStep::Produced(first_outgoing) = fixture.source.step_track() else {
        panic!("the active decoder must establish an exact production frontier");
    };
    assert_eq!(produced_data(first_outgoing).meta.frame_offset, 0);
    assert!(fixture.source.decode.active().staged_span().is_none());
    let planned_cut = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    let cut = if stale_landing {
        let TrackStep::Produced(outgoing) = fixture.source.step_track() else {
            panic!("the outgoing must advance beyond the plan's landing snapshot");
        };
        let outgoing = produced_data(outgoing);
        assert_route_signal(&outgoing, planned_cut);
        assert!(fixture.source.decode.active().staged_span().is_none());
        outgoing.meta.frame_range().end
    } else {
        planned_cut
    };
    let landing = spec(consts::SAMPLE_RATE)
        .duration_for(cut)
        .expect("abandoned fixture landing fits Duration");
    let plan = abandoned_incoming_plan_at(planned_cut);
    let transition = plan.transition();
    assert_eq!(
        transition.outgoing_disposition(),
        OutgoingDisposition::Abandoned
    );
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_abandoned_incoming_progress(&mut fixture, transition).await;

    assert_eq!(fixture.control.landing(), Some(landing));
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert_eq!(fixture.control.promote_calls(), 1);
    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
    let TrackStep::Produced(incoming) = fixture.source.step_track() else {
        panic!("the hard-cut incoming must continue from its staged exact cut");
    };
    let incoming = produced_data(incoming);
    assert_route_signal(&incoming, cut);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(fixture.control.promote_calls(), 1);
}

#[kithara::test(tokio)]
async fn promotion_preserves_the_normalized_timeline_gap(route_pcm: RoutePcm) {
    const ACTIVE_GAP: u64 = 17;
    const INCOMING_GAP: u64 = 3;

    let mut fixture = route_signal_source_with_gaps(&route_pcm, ACTIVE_GAP, INCOMING_GAP).await;
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;
    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Produced(_)
    ));
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert_eq!(
        fixture.source.decode.active().timeline_gap(),
        ACTIVE_GAP,
        "the promoted generation must retain the splice proof's shared timeline origin"
    );
}

/// The incoming lands *on* the outgoing decode frontier, never ahead of it.
///
/// A promotion proof mints only when the outgoing enters the incoming staged
/// span. The outgoing stops decoding when its PCM ring fills. A landing ahead
/// of the frontier waits on progress nobody owes, so the switch stalls. The
/// frontier moves one chunk at a time here. A non-whole-chunk landing was
/// pushed past it.
#[kithara::test(tokio)]
async fn incoming_lands_on_the_outgoing_frontier_not_ahead_of_it(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let plan = incoming_plan();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();

    // A frontier has to exist before it can be landed against: until the
    // outgoing decodes, the source plans with no landing at all.
    let mut landing = None;
    for _ in 0..64 {
        yield_now().await;
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        landing = fixture.control.landing();
        if landing.is_some() {
            break;
        }
        if !matches!(
            fixture.source.step_track(),
            TrackStep::Produced(_) | TrackStep::StateChanged
        ) {
            break;
        }
    }

    let landing = landing.expect("an exact transition plans against the outgoing frontier");
    let frames = num_traits::cast::<f64, u64>(
        (landing.as_secs_f64() * f64::from(consts::SAMPLE_RATE)).round(),
    )
    .unwrap_or(u64::MAX);
    let chunk = u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX);
    assert_eq!(
        frames % chunk,
        0,
        "landing {landing:?} is {frames} frames — not a whole chunk, so it sits past \
         the frontier the promotion proof is stated against"
    );
}

#[kithara::test(tokio)]
async fn locked_promotion_keeps_primed_incoming_and_outgoing_authoritative(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Deferred);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(first_outgoing) = fixture.source.step_track() else {
        panic!("outgoing must remain audible while incoming PCM is first staged");
    };
    assert_eq!(produced_data(first_outgoing).meta.frame_offset, 0);

    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;

    assert_eq!(fixture.control.promote_calls(), 1);
    assert!(fixture.source.decode.incoming_is_priming(transition));
    let incoming_first = fixture
        .source
        .decode
        .incoming_staged_span()
        .map(|(first, _, _)| first);
    assert_eq!(
        incoming_first,
        Some(u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX)),
        "deferred publication must restore the owned, cut-trimmed incoming generation"
    );
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
    let TrackStep::Produced(next_outgoing) = fixture.source.step_track() else {
        panic!("publication lock must not interrupt outgoing PCM");
    };
    assert_eq!(
        produced_data(next_outgoing).meta.frame_offset,
        u64::try_from(consts::ROUTE_CHUNK_FRAMES).unwrap_or(u64::MAX)
    );
    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 2).await;
    assert_eq!(fixture.control.promote_calls(), 2);
    let incoming_first = fixture
        .source
        .decode
        .incoming_staged_span()
        .map(|(first, _, _)| first);
    assert_eq!(
        incoming_first,
        Some(u64::try_from(consts::ROUTE_CHUNK_FRAMES.saturating_mul(2)).unwrap_or(u64::MAX))
    );

    fixture.control.set_promotion(VariantPromotion::Promoted);
    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 3).await;

    assert_eq!(fixture.control.promote_calls(), 3);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(1)
    );
    let expected_offset =
        u64::try_from(consts::ROUTE_CHUNK_FRAMES.saturating_mul(2)).unwrap_or(u64::MAX);
    let TrackStep::Produced(incoming) = fixture.source.step_track() else {
        panic!("the restored incoming generation must produce after publication unlock");
    };
    assert_route_signal(&produced_data(incoming), expected_offset);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(fixture.control.promote_calls(), 3);
}

#[kithara::test(tokio)]
async fn stale_prepared_promotion_returns_incoming_for_shell_retirement(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Stale);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;
    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(outgoing) = fixture.source.step_track() else {
        panic!("outgoing must name the cut before stale publication");
    };
    assert_eq!(produced_data(outgoing).meta.frame_offset, 0);
    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;

    assert_eq!(fixture.control.promote_calls(), 1);
    assert!(fixture.source.decode.incoming_transition().is_none());
    assert_eq!(fixture.drops.lock().as_slice(), &[99]);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn gapless_eof_flushes_once_and_drains_every_frame_across_repeated_ticks(
    route_pcm: RoutePcm,
) {
    const RAW_CHUNKS: usize = 4;
    const TRAILING_FRAMES: u64 = 300;

    let mut fixture = route_signal_source_with_gapless_eof(
        &route_pcm,
        consts::SAMPLE_RATE,
        GaplessInfo::new(0, TRAILING_FRAMES),
        RAW_CHUNKS,
    )
    .await;
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Deferred);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;

    let expected = RAW_CHUNKS
        .saturating_mul(consts::ROUTE_CHUNK_FRAMES)
        .saturating_sub(usize::try_from(TRAILING_FRAMES).unwrap_or(usize::MAX));
    let mut frames = 0usize;
    let mut next_offset = 0u64;
    // Drain while the deferred transition is in flight until the source
    // exhausts; EOF must stay held for the transition and never surface.
    while !fixture.source.decode.active().is_source_exhausted() {
        hang_tick!();
        match fixture.source.step_track() {
            TrackStep::Produced(fetch) => {
                let chunk = produced_data(fetch);
                assert_eq!(chunk.meta.frame_offset, next_offset);
                next_offset = next_offset.saturating_add(u64::from(chunk.meta.frames));
                frames = frames.saturating_add(chunk.frames());
                if chunk.frames() != 0 {
                    hang_reset!();
                }
            }
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Eof => panic!("EOF must stay held while a transition is in flight"),
            TrackStep::Failed(_) => panic!("finite gapless fixture must reach EOF cleanly"),
        }
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }

    // Resolve the wedged transition: the next promote attempt retires the
    // incoming, releasing the held EOF so it can finalize and flush the
    // gapless boundary exactly once.
    fixture.control.set_promotion(VariantPromotion::Stale);
    hang_reset!();
    loop {
        hang_tick!();
        match fixture.source.step_track() {
            TrackStep::Produced(fetch) => {
                let chunk = produced_data(fetch);
                assert_eq!(chunk.meta.frame_offset, next_offset);
                next_offset = next_offset.saturating_add(u64::from(chunk.meta.frames));
                frames = frames.saturating_add(chunk.frames());
                if chunk.frames() != 0 {
                    hang_reset!();
                }
            }
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Eof => break,
            TrackStep::Failed(_) => panic!("finite gapless fixture must reach EOF cleanly"),
        }
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }

    assert_eq!(
        frames, expected,
        "EOF must release every non-trimmed frame once"
    );
    assert_eq!(next_offset, u64::try_from(expected).unwrap_or(u64::MAX));
}

#[kithara::test(tokio)]
async fn newer_ticket_supersedes_only_incoming_generation(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let (first, second) = successive_incoming_plans();
    let first_transition = first.transition();
    let second_transition = second.transition();
    fixture.control.set_exact_plan(first);
    fixture.control.set_exact_reader_ready();

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, first_transition).await;
    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    let TrackStep::Produced(outgoing) = fixture.source.step_track() else {
        panic!("outgoing must remain audible while the first incoming generation is staged");
    };
    assert_eq!(produced_data(outgoing).meta.frame_offset, 0);

    fixture.control.set_exact_plan(second);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Deferred);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    wait_for_incoming_priming(&mut fixture, second_transition).await;
    assert!(fixture.source.decode.incoming_is_priming(second_transition));
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );
    wait_for_retired_decoder(&fixture.drops, 99).await;
    assert_eq!(fixture.drops.lock().as_slice(), &[99]);
}

#[kithara::test(tokio)]
async fn stale_incoming_completion_retires_generation_in_shell(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let (first, second) = successive_incoming_plans();
    let first_transition = first.transition();
    let second_transition = second.transition();
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(first_transition, OutgoingFrontier::Awaiting)
            .is_none()
    );
    assert!(
        fixture
            .source
            .decode
            .incoming_is_preparing(first_transition)
    );
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(second_transition, OutgoingFrontier::Awaiting)
            .is_none()
    );
    let rejected = crate::pipeline::decode::transition_promotion::preparation::fixtures::install(
        &mut fixture.source.decode,
        first_transition,
        DecoderGeneration::new(
            Box::new(TestDecoder::new(77, fixture.drops.clone())),
            Some(media_info(1)),
            0,
            None,
            None,
            GaplessMode::Disabled,
        ),
    );
    assert!(rejected.is_some());
    assert!(fixture.drops.lock().is_empty());
    drop(rejected);
    fixture.source.finish_deferred();
    assert_eq!(fixture.drops.lock().as_slice(), &[77]);
    assert_eq!(
        fixture
            .source
            .decode
            .active()
            .media_info()
            .and_then(|info| info.variant_index),
        Some(0)
    );

    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let mut events = watch_variant_events(&mut fixture);
    let (first, second) = successive_incoming_plans();
    let first_transition = first.transition();
    let second_transition = second.transition();
    fixture.control.set_exact_plan(first);
    fixture.control.set_exact_reader_ready();
    let mut gate = gate_incoming_factory(&mut fixture.source);
    fixture.source.prepare_deferred();
    gate.wait_entered().await;
    fixture.control.set_exact_plan(second);
    fixture.source.prepare_deferred();
    let current = fixture.source.decode.incoming_transition();
    gate.release();
    wait_for_retired_decoder(&fixture.drops, 99).await;
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    assert_eq!(current, Some(second_transition));
    assert_ne!(current, Some(first_transition));
    assert!(
        fixture
            .source
            .decode
            .incoming_is_preparing(second_transition)
    );
    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(fixture.control.promote_calls(), 0);
    assert_eq!(fixture.drops.lock().as_slice(), &[99]);
    assert_no_variant_event(&mut events);
    let TrackStep::Produced(fetch) = fixture.source.step_track() else {
        panic!("stale completion must preserve outgoing PCM");
    };
    assert_route_signal(&produced_data(fetch), 0);

    fixture.source.abandon_incoming();
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    drop(
        fixture
            .source
            .decode
            .begin_incoming(transition, OutgoingFrontier::Awaiting),
    );
    let (sender, receiver) = mpsc::channel();
    let (requests, _requested) = platform::channel();
    assert!(fixture.source.decode.begin_incoming_build(
        transition,
        crate::pipeline::decode::transition_promotion::preparation::IncomingPreparationOwner {
            requests,
            completion: receiver,
        }
    ));
    drop(sender);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(fixture.source.decode.incoming_transition(), None);
    assert_eq!(fixture.control.aborted_transition(), Some(transition));
    assert!(matches!(fixture.source.phase, OwnerPhase::Decoding));
}

#[kithara::test(tokio)]
async fn incoming_media_facts_choose_reader_profile(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    fixture.control.enable_byte_map();
    let template = incoming_plan();
    let mut incoming_media = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Mp3))
        .maybe_container(Some(ContainerFormat::MpegAudio))
        .build();
    incoming_media.variant_index = Some(1);
    let plan = VariantReaderPlan::new(
        template.transition(),
        incoming_media.clone(),
        template.landing_time(),
    );
    fixture.control.set_exact_plan(plan);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();

    let byte_map = fixture.source.shared_stream.byte_map();
    let expected = DecoderBuilder::reader_profile(&incoming_media, byte_map.as_deref());
    let active = DecoderBuilder::reader_profile(&media_info(0), byte_map.as_deref());
    assert_ne!(expected, active);
    assert_eq!(fixture.control.prepared_profile(), Some(expected));
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn exact_promotion_emits_variant_switch_decoder_event(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    let bus = EventBus::new(16);
    let mut events = bus.subscribe();
    fixture.source.emit = Arc::new(DeferredBus::new(bus, 16));
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    wait_for_incoming_priming(&mut fixture, transition).await;
    // Retain the 1,764-frame join after the first 256-frame output packet.
    for _ in 0..7 {
        assert!(matches!(
            fixture.source.step_track(),
            TrackStep::StateChanged
        ));
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
    }
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Produced(_)
    ));
    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;

    let mut changed = false;
    while let Ok(envelope) = events.try_recv() {
        hang_tick!();
        changed |= matches!(
            envelope.event,
            DecoderEvent::DecoderChanged {
                cause: DecoderChangeCause::VariantSwitch,
                variant: Some(1),
                ..
            }
        );
        hang_reset!();
    }
    assert!(changed);
}

#[kithara::test(tokio)]
async fn failed_seek_commits_its_epoch_for_the_terminal_marker(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    drop(fixture.source.decode.replace_active(DecoderGeneration::new(
        Box::new(
            TestDecoder::new(8, fixture.drops.clone()).with_seek_error(DecodeError::Interrupted),
        ),
        Some(media_info(0)),
        0,
        None,
        None,
        GaplessMode::Disabled,
    )));
    let result = fixture.source.seek(Duration::from_secs(2));
    assert!(matches!(
        result,
        Err(crate::AudioReadError::Decode(DecodeError::Interrupted))
    ));
    assert!(matches!(fixture.source.step_track(), TrackStep::Failed(_)));
}

#[kithara::test(tokio)]
async fn abandoning_incoming_transition_wakes_parked_worker_for_exhausted_source(
    route_pcm: RoutePcm,
) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    drop(
        fixture
            .source
            .decode
            .begin_incoming(transition, OutgoingFrontier::Awaiting),
    );
    fixture.source.decode.mark_source_exhausted();
    assert!(matches!(fixture.source.step_track(), TrackStep::Blocked(_)));

    let notified = wake.notified();
    fixture.source.abandon_incoming();
    assert!(
        timeout(Duration::from_millis(50), notified).await.is_ok(),
        "abandoning an incoming transition must wake the parked worker"
    );
    assert!(
        !matches!(fixture.source.step_track(), TrackStep::Blocked(_)),
        "after abandoning incoming transition, exhausted source must advance instead of staying parked"
    );
}

#[kithara::test(tokio)]
async fn locked_ready_transition_survives_outgoing_eof_until_unlock(route_pcm: RoutePcm) {
    use std::sync::atomic::Ordering;

    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let wake = PreparationWake::install(&mut fixture.source);
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Produced(_)
    ));
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture
        .control
        .exact_reader_deferred
        .store(true, Ordering::Release);
    fixture.control.set_promotion(VariantPromotion::Promoted);
    fixture.source.decode.mark_source_exhausted();

    for _ in 0..2 {
        fixture.source.prepare_deferred();
        fixture.source.finish_deferred();
        assert_eq!(fixture.control.aborted_transition(), None);
        assert!(fixture.source.decode.incoming_is_preparing(transition));
        assert_eq!(
            fixture.source.transition_wait_reason(),
            crate::WaitingReason::Waiting
        );
    }

    fixture
        .control
        .exact_reader_deferred
        .store(false, Ordering::Release);
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert!(!fixture.source.decode.incoming_is_preparing(transition));
    wait_for_promotion_attempt(&mut fixture, &wake, transition, 1).await;
    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(fixture.source.decode.incoming_transition(), None);
}

#[kithara::test(tokio)]
async fn retained_preparing_with_outgoing_eof_and_no_demand_aborts_and_wakes(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let wake = PreparationWake::install(&mut fixture.source);
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    drop(
        fixture
            .source
            .decode
            .begin_incoming(transition, OutgoingFrontier::Awaiting),
    );
    fixture.source.decode.mark_source_exhausted();
    assert!(matches!(fixture.source.step_track(), TrackStep::Blocked(_)));

    let notified = wake.notified();
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert!(
        timeout(Duration::from_millis(50), notified).await.is_ok(),
        "aborting an unbacked preparing transition at outgoing EOF must wake the parked worker"
    );
    assert_eq!(fixture.source.decode.incoming_transition(), None);
    assert_eq!(fixture.control.aborted_transition(), Some(transition));
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::StateChanged
    ));
    assert!(matches!(fixture.source.step_track(), TrackStep::Eof));
}

#[kithara::test(tokio)]
async fn retained_preparing_with_outgoing_eof_and_active_demand_is_not_aborted(
    route_pcm: RoutePcm,
) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_demand_in_flight(true);
    drop(
        fixture
            .source
            .decode
            .begin_incoming(transition, OutgoingFrontier::Awaiting),
    );
    fixture.source.decode.mark_source_exhausted();

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(
        fixture.source.decode.incoming_transition(),
        Some(transition)
    );
    assert_eq!(fixture.control.aborted_transition(), None);
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Blocked(crate::WaitingReason::WaitingDemand)
    ));
}

#[kithara::test(tokio)]
#[case::during_demand_probe(false)]
#[case::after_preparing_poll(true)]
async fn retained_preparing_with_outgoing_eof_recovers_when_reader_becomes_ready_before_abort_check(
    route_pcm: RoutePcm,
    #[case] complete_after_preparing: bool,
) {
    struct ReadyAfterPreparingPollControl {
        inner: Arc<crate::pipeline::source::tests::rebuild::TestControl>,
        demand_probed: std::sync::atomic::AtomicBool,
        ready_after_poll: std::sync::atomic::AtomicBool,
        complete_after_preparing: bool,
    }

    impl kithara_stream::VariantControl for ReadyAfterPreparingPollControl {
        fn abort_variant(&self, transition: VariantTransition) -> bool {
            self.inner.abort_variant(transition)
        }

        fn bind_active_reader(
            &self,
            reader: kithara_stream::OpenedReader,
        ) -> kithara_stream::OpenedReader {
            self.inner.bind_active_reader(reader)
        }

        fn format_change_segment_range(
            &self,
        ) -> kithara_stream::StreamResult<std::ops::Range<u64>> {
            self.inner.format_change_segment_range()
        }

        fn plan_variant_reader(
            &self,
            landing: Option<Duration>,
        ) -> kithara_stream::StreamResult<Option<VariantReaderPlan>> {
            self.inner.plan_variant_reader(landing)
        }

        fn prepare_variant_reader(
            &self,
            plan: VariantReaderPlan,
            profile: kithara_stream::ReaderProfile,
        ) -> kithara_stream::StreamResult<Option<VariantTransition>> {
            self.inner.prepare_variant_reader(plan, profile)
        }

        fn promote_variant(&self, transition: VariantTransition) -> VariantPromotion {
            self.inner.promote_variant(transition)
        }

        fn take_prepared_variant_reader(
            &self,
            transition: VariantTransition,
        ) -> kithara_stream::StreamResult<kithara_stream::VariantReaderTake> {
            assert!(
                self.demand_probed
                    .load(std::sync::atomic::Ordering::Acquire),
                "demand must be observed before the readiness decision"
            );
            let result = self.inner.take_prepared_variant_reader(transition);
            if self.complete_after_preparing {
                self.inner.set_exact_reader_ready();
                self.ready_after_poll
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            result
        }

        fn transition_demand_in_flight(&self, _transition: VariantTransition) -> bool {
            self.demand_probed
                .store(true, std::sync::atomic::Ordering::Release);
            if !self.complete_after_preparing {
                self.inner.set_exact_reader_ready();
            }
            self.complete_after_preparing
                && !self
                    .ready_after_poll
                    .load(std::sync::atomic::Ordering::Acquire)
        }
    }

    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Produced(_)
    ));
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_promotion(VariantPromotion::Promoted);
    let control = Arc::new(ReadyAfterPreparingPollControl {
        inner: Arc::clone(&fixture.control),
        demand_probed: std::sync::atomic::AtomicBool::new(false),
        ready_after_poll: std::sync::atomic::AtomicBool::new(false),
        complete_after_preparing,
    });
    fixture.source.variant_control = Some(control.clone());
    fixture.source.decode.mark_source_exhausted();

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert!(
        control
            .demand_probed
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert_eq!(fixture.control.aborted_transition(), None);
    assert_eq!(
        fixture.source.decode.incoming_transition(),
        Some(transition)
    );

    assert_eq!(
        fixture.source.transition_wait_reason(),
        crate::WaitingReason::Waiting
    );
    assert_eq!(
        fixture.control.take_calls(),
        1,
        "one readiness decision per pass"
    );
    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert!(!fixture.source.decode.incoming_is_preparing(transition));

    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;
    assert_eq!(fixture.source.decode.incoming_transition(), None);
    assert_eq!(fixture.control.promote_calls(), 1);
}

#[kithara::test(tokio)]
async fn retained_building_with_outgoing_eof_completes_when_build_delivers(route_pcm: RoutePcm) {
    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let preparation_wake = PreparationWake::install(&mut fixture.source);
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Produced(_)
    ));
    let plan = incoming_plan();
    let transition = plan.transition();
    fixture.control.set_exact_plan(plan);
    fixture.control.set_exact_reader_ready();
    fixture.control.set_promotion(VariantPromotion::Promoted);
    fixture.control.set_demand_in_flight(true);

    fixture.source.prepare_deferred();
    fixture.source.finish_deferred();
    assert_eq!(
        fixture.source.decode.incoming_transition(),
        Some(transition)
    );
    assert!(!fixture.source.decode.incoming_is_preparing(transition));

    fixture.source.decode.mark_source_exhausted();
    assert!(matches!(
        fixture.source.step_track(),
        TrackStep::Blocked(crate::WaitingReason::WaitingDemand)
    ));

    wait_for_promotion_attempt(&mut fixture, &preparation_wake, transition, 1).await;
    assert_eq!(fixture.source.decode.incoming_transition(), None);
    assert_eq!(fixture.control.promote_calls(), 1);
}

#[kithara::test(native, tokio)]
async fn outgoing_eof_does_not_park_incoming_on_packet_metadata_publication(route_pcm: RoutePcm) {
    use std::{
        io::{self, Cursor, Read, Seek, SeekFrom},
        ops::Range,
        sync::atomic::{AtomicBool, Ordering},
        task::Poll,
    };

    use kithara_decode::{
        DecoderBackend, DecoderChunkOutcome, DecoderConfig, InputState, PrepareWait,
    };
    use kithara_resampler::NoResamplerBackend;
    use kithara_stream::{ByteMap, ReaderControl, SegmentDescriptor};
    use kithara_test_fixtures::assets;

    use crate::pipeline::decode::{
        transition::IncomingPrime, transition_promotion::preparation::IncomingPreparationRequest,
    };

    struct PrefixInput(Cursor<&'static [u8]>);

    impl Read for PrefixInput {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if bytes.is_empty() {
                return Ok(0);
            }
            let position = usize::try_from(self.0.position()).expect("fixture byte position");
            let available = 16_384_usize.saturating_sub(position);
            if available == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let len = bytes.len().min(available);
            self.0.read(&mut bytes[..len])
        }
    }

    impl Seek for PrefixInput {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }

    struct PublishingMap(AtomicBool);

    impl ByteMap for PublishingMap {
        fn init_segment_range(&self) -> Range<u64> {
            0..0
        }

        fn len(&self) -> Option<u64> {
            None
        }

        fn segment_after_byte(&self, _byte: u64) -> Option<SegmentDescriptor> {
            None
        }

        fn segment_at_time(&self, _time: Duration) -> Option<SegmentDescriptor> {
            None
        }

        fn segment_count(&self) -> Option<u32> {
            None
        }

        fn poll_segment_at_byte(&self, _byte: u64) -> Poll<Option<SegmentDescriptor>> {
            if self.0.load(Ordering::Acquire) {
                Poll::Pending
            } else {
                Poll::Ready(None)
            }
        }
    }

    let mut fixture = route_signal_source(&route_pcm, consts::SAMPLE_RATE).await;
    let frontier = OutgoingFrontier::Exact {
        frame: 0,
        rate: consts::SAMPLE_RATE,
    };
    drop(
        fixture
            .source
            .decode
            .begin_incoming(incoming_plan().transition(), frontier),
    );
    fixture.source.decode.mark_source_exhausted();
    let target = fixture
        .source
        .decode
        .incoming_preparation(frontier)
        .expect("EOF incoming target");
    let pools = fixture.pools.clone();
    spawn_blocking_on(&Handle::current(), move || {
        let bytes = assets::fixed_constant_wav_cd_half_44100().bytes();
        let publication = Arc::new(PublishingMap(AtomicBool::new(true)));
        let config = DecoderConfig::<NoResamplerBackend, _>::builder()
            .backend(DecoderBackend::Symphonia)
            .pools(pools)
            .byte_map(publication.clone())
            .reader_control(ReaderControl::new(None))
            .gapless(false)
            .build();
        let mut decoder =
            DecoderBuilder::create_with_probe(PrefixInput(Cursor::new(bytes)), Some("wav"), config)
                .expect("resident incoming WAV");
        decoder.prepare_next_chunk_with_wait(PrepareWait::Wait);
        assert_eq!(decoder.input_state(), InputState::Busy);
        let generation = DecoderGeneration::new(
            decoder,
            Some(MediaInfo::try_from(bytes).expect("incoming WAV metadata")),
            0,
            None,
            None,
            GaplessMode::Disabled,
        );
        let prepared = IncomingPreparationRequest { generation, target }.prepare(PrepareWait::Poll);
        assert_eq!(
            prepared.outcome.expect("metadata retry pass"),
            IncomingPrime::Advanced
        );
        assert!(!prepared.generation.is_finished());

        publication.0.store(false, Ordering::Release);
        let mut generation = prepared.generation;
        generation
            .prepare_deferred_with_wait(true, GaplessMode::Disabled, PrepareWait::Wait)
            .expect("published incoming packet");
        let DecoderChunkOutcome::Chunk(chunk) =
            generation.next_chunk().expect("retained incoming PCM")
        else {
            panic!("publication must retain the incoming packet");
        };
        assert_eq!(chunk.meta.frame_offset, 0);
        assert!(chunk.samples.iter().all(|sample| *sample == 0.5));
    })
    .await
    .expect("incoming preparation owner");
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_platform::tokio::sync::mpsc;

    use crate::pipeline::decode::transition_promotion::preparation::IncomingPreparationRequest;

    pub(super) fn channel() -> (
        mpsc::Sender<IncomingPreparationRequest>,
        mpsc::Receiver<IncomingPreparationRequest>,
    ) {
        mpsc::channel(1)
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_platform::sync::mpsc;

    use crate::pipeline::decode::transition_promotion::preparation::IncomingPreparationRequest;

    pub(super) fn channel() -> (
        mpsc::Sender<IncomingPreparationRequest>,
        mpsc::Receiver<IncomingPreparationRequest>,
    ) {
        mpsc::channel()
    }
}
