use std::num::NonZeroU32;

use firewheel::{ActivateInfo, FirewheelConfig, backend::BackendProcessInfo, node::StreamStatus};
use kithara_platform::time::Duration;
use kithara_play::{FxRackSnapshot, FxSlotAddress::Rack, FxSlotRefusal};
use kithara_test_utils::kithara;

use super::{GraphError, SessionGraph};
use crate::rt::MasterNode;

fn stereo_output_info() -> ActivateInfo {
    ActivateInfo {
        sample_rate: NonZeroU32::new(48_000).expect("rate"),
        max_block_frames: NonZeroU32::new(128).expect("block"),
        num_stream_in_channels: 0,
        num_stream_out_channels: 2,
        input_to_output_latency_seconds: 0.0,
    }
}

#[kithara::test]
fn a_refused_fx_activation_stays_armed_for_the_next_attempt_on_the_same_graph() {
    let mut graph = SessionGraph::new(FirewheelConfig::default());
    graph.set_fx_on_first_activate(Box::new(|_| {
        Err(FxSlotRefusal::NegotiatedMismatch { slot: Rack(0) })
    }));

    for attempt in ["first", "second"] {
        assert!(
            matches!(
                graph.activate(stereo_output_info()),
                Err(GraphError::Fx(FxSlotRefusal::NegotiatedMismatch {
                    slot: Rack(0)
                }))
            ),
            "the {attempt} activation of the same graph is refused"
        );
    }
    assert!(
        graph.take_activated_fx_snapshot().is_none(),
        "no settled snapshot was published"
    );
    assert!(!graph.is_active(), "no processor was started");
}

#[kithara::test]
fn a_successful_fx_activation_releases_its_first_activation_handler() {
    let mut graph = SessionGraph::new(FirewheelConfig::default());
    graph.set_fx_on_first_activate(Box::new(|_| Ok(FxRackSnapshot::default())));

    let processor = graph
        .activate(stereo_output_info())
        .expect("activation with conforming defaults");
    assert!(graph.take_activated_fx_snapshot().is_some());
    drop(processor);

    graph
        .activate(stereo_output_info())
        .expect("a later activation of the same graph");
    assert!(
        graph.take_activated_fx_snapshot().is_none(),
        "the handler ran only until an activation succeeded"
    );
}

#[kithara::test]
fn pressure_retains_the_real_node_until_two_observed_process_polls() {
    let mut graph = SessionGraph::new(FirewheelConfig {
        channel_capacity: 2,
        ..FirewheelConfig::default()
    });
    let mut processor = graph
        .activate(ActivateInfo {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            max_block_frames: NonZeroU32::new(128).expect("block"),
            num_stream_in_channels: 0,
            num_stream_out_channels: 2,
            input_to_output_latency_seconds: 0.0,
        })
        .expect("initial actual output");
    let node = graph.add_node(MasterNode, None).expect("real master node");
    graph
        .connect(node, graph.graph_out_node_id(), &[(0, 0), (1, 1)], true)
        .expect("real output route");
    graph.update().expect("second occupied command slot");
    assert!(matches!(graph.remove_node(node), Err(GraphError::Full)));
    assert!(
        graph.node_info(node).is_some(),
        "pressure precedes graph mutation"
    );
    let block = || BackendProcessInfo {
        frames: 1,
        process_timestamp: None,
        duration_since_stream_start: Duration::ZERO,
        input_stream_status: StreamStatus::empty(),
        output_stream_status: StreamStatus::empty(),
        dropped_frames: 0,
        process_to_playback_delay: None,
    };
    processor.render(&mut [0.0; 2], block());
    assert!(
        matches!(graph.remove_node(node), Err(GraphError::Full)),
        "one publication is not a queue receipt"
    );
    assert!(graph.node_info(node).is_some());
    processor.render(&mut [0.0; 2], block());
    graph
        .remove_node(node)
        .expect("reserved removal after a subsequent poll");
    graph
        .update()
        .expect("complete removal schedule fits its actual reservation");
    assert!(graph.node_info(node).is_none());
    let before = graph.heartbeat();
    drop(processor);
    assert_eq!(
        graph.heartbeat(),
        before,
        "cold settlement adds no audio frames"
    );
    assert!(!graph.is_active());
}
