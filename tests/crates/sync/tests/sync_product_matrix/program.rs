use kithara::{link::SyncStatus, play::TrackCommand, sync::SpeedCurve};
use kithara_integration_tests::offline::linked::LinkProbeCommand;
use num_traits::ToPrimitive;

use super::{cases::*, harness::*, imports::*, rows::tunnel_sources};

/// A synchronized seek with an unchanged 120 BPM Host law.
const TUNNEL_SEEK_PROGRAM: SyncCase = SyncCase {
    id: "tunnel-local-seek-program",
    ride: TempoRide::Hold(120.0),
    ..TUNNEL_STEADY_PROGRAM
};

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock PCM proof")
)]
async fn tunnel_keeps_one_constant_program_and_full_quanta_for_twenty_seconds() {
    let prepared = tunnel_sources().await;
    let case = TUNNEL_STEADY_PROGRAM;
    let quantum = 128;
    let mut harness =
        ProductHarness::new_for_block(case, &prepared, TUNNEL_CUE, Audible::Deck(0), quantum).await;
    harness.run_operations(case).await;
    harness.ride_tempo(case).await;
    let _ = harness.capture(case).await;
    let deck = harness.decks[0].clone();
    let counts = deck.observe(|observation| {
        let law = observation
            .speeds
            .last()
            .map(|speed| &speed.curve)
            .or_else(|| observation.cue_curves.last().map(|cue| &cue.curve))
            .expect("an accepted speed program");
        assert!(matches!(law, SpeedCurve::Constant(_)), "{law:?}");
        (observation.speeds.len(), observation.cue_curves.len())
    });
    let item = deck.current().expect("selected Tunnel").id;
    let model = harness.provider_grid(0);
    for metadata_only in [false, true] {
        let mut raw = model.as_raw().clone();
        if metadata_only {
            raw.revision = raw.revision.checked_add(1).expect("next revision");
        }
        harness
            .host
            .send(LinkedHostCommand::Grid {
                deck: deck.id(),
                answer: GridAnswer {
                    item,
                    model: Ok(BeatGridModel::try_from(raw).expect("same source geometry")),
                },
            })
            .await
            .expect("deliver repeated geometry");
        harness.settle(case, 4).await;
        assert_eq!(
            deck.observe(|observation| (observation.speeds.len(), observation.cue_curves.len())),
            counts,
            "the same geometry must keep the accepted law"
        );
    }
    let mut stale = model.as_raw().clone();
    for beat in &mut stale.beats {
        beat.at *= 0.9;
    }
    harness
        .host
        .send(LinkedHostCommand::Grid {
            deck: deck.id(),
            answer: GridAnswer {
                item,
                model: Ok(BeatGridModel::try_from(stale).expect("stale source geometry")),
            },
        })
        .await
        .expect("deliver stale geometry");
    harness.settle(case, 4).await;
    let first = usdt_trace::events_of("chunk_admitted").len();
    let frames = usize::try_from(case.sample_rate).expect("rate") * 20;
    let pcm = harness.capture_frames(case, frames, quantum).await;
    assert_eq!(pcm.len(), frames * usize::from(CHANNELS));
    assert!(pcm.iter().any(|sample| sample.abs() > 0.01));
    let events = usdt_trace::events_of("chunk_admitted");
    let packets: Vec<_> = events[first..]
        .iter()
        .filter_map(|event| event.field("frames"))
        .filter(|frames| *frames > 0)
        .collect();
    assert!(!packets.is_empty(), "the packet tape contains produced PCM");
    assert!(packets.iter().all(|frames| *frames == 128), "{packets:?}");
    let (_, overflowed) = usdt_trace::recorded();
    assert!(!overflowed, "every admitted packet remains observable");
    for (snapshot, _) in deck.read_snapshot().await {
        assert_eq!(snapshot.sync, SyncStatus::On);
    }
    assert_eq!(
        deck.observe(|observation| (observation.speeds.len(), observation.cue_curves.len())),
        counts
    );
    let failures = harness.grid_binding_failures(case).await;
    assert!(failures.is_empty(), "{failures:?}");
    let wrong = prepared.provider().wrong_control_reference(0);
    let wrong = kithara_integration_tests::pcm_oracle::prepared_native(&wrong)
        .expect("independent wrong-source control");
    let failures = harness.physical_failures(case, 0, &pcm, &wrong, None).await;
    assert!(failures.is_empty(), "{failures:?}");
    drop(deck);
    harness.close().await;
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Long),
    flash(false),
    ignore(flash, "real-clock PCM proof")
)]
async fn a_local_synced_seek_keeps_host_identity_and_its_pcm_boundary_across_partitions() {
    let prepared = tunnel_sources().await;
    let case = TUNNEL_SEEK_PROGRAM;
    let at = SessionFrame::new(1_152_000);
    let mut takes = Vec::new();
    for callback in [97, 257] {
        let mut harness = ProductHarness::new(case, &prepared, TUNNEL_CUE, Audible::Deck(0)).await;
        harness.run_operations(case).await;
        harness.ride_tempo(case).await;
        let _ = harness.capture(case).await;
        let before = harness.host.session_grid().await.stamp();
        let issued = harness.host.position();
        let remaining = i64::from(at)
            .checked_sub(i64::try_from(issued).expect("session cursor"))
            .filter(|frames| *frames > 0)
            .expect("fixed seek stays beyond the ready prefix");
        let model = harness.provider_grid(0);
        let target = Duration::from_secs_f64(model.geometry().beats()[32].at);
        let deck = harness.decks[0].clone();
        let item = deck.current().expect("selected seek identity").id;
        let first = deck.observe(|observation| observation.speeds.len());
        let snapshot = deck
            .read_snapshot()
            .await
            .into_iter()
            .find(|(snapshot, _)| snapshot.track.item == item)
            .expect("selected track snapshot")
            .0;
        let declick = snapshot.track.declick;
        deck.probe(LinkProbeCommand::Track {
            item,
            command: TrackCommand::Jump { to: target, at },
        });
        let frames = usize::try_from(remaining).expect("capture interval") + 1_024;
        let pcm = harness.capture_frames(case, frames, callback).await;
        assert_eq!(harness.host.session_grid().await.stamp(), before);
        deck.observe(|observation| {
            let [speed] = &observation.speeds[first..] else {
                panic!("one local seek admits one track law");
            };
            assert_eq!(speed.item, item);
            assert_eq!(speed.landing, Some((target, at)));
        });
        let geometry = harness
            .captured_source_geometry(case, frames)
            .expect("actual consumed PCM geometry");
        let law = &geometry[0];
        let positions: Vec<_> = [0_i64, 1, 127, 511]
            .into_iter()
            .map(|offset| {
                let relative = remaining + offset;
                let (start, interval) = law
                    .range(..=relative)
                    .next_back()
                    .expect("PCM covers the seek boundary");
                let local = u64::try_from(relative - start).expect("local output frame");
                let position = interval.source.position_at(local).expect("source position");
                let origin = interval.identity.media_origin.expect("content origin");
                let elapsed = Duration::from_secs_f64(
                    offset.to_f64().expect("output offset") / 48_000.0 * 120.0 / 128.0,
                );
                assert!(position.abs_diff(origin + target + elapsed) <= Duration::from_nanos(1));
                position - origin
            })
            .collect();
        takes.push(positions);
        let wrong = prepared.provider().wrong_control_reference(0);
        let wrong = kithara_integration_tests::pcm_oracle::prepared_native(&wrong)
            .expect("independent wrong-source control");
        let failures = harness
            .physical_failures(case, 0, &pcm, &wrong, Some((at - declick, at)))
            .await;
        assert!(failures.is_empty(), "{failures:?}");
        drop(deck);
        harness.close().await;
    }
    assert_eq!(takes[0], takes[1]);
}
