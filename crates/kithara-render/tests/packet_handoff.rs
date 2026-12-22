//! Steady packet handoff after pool prepare must not allocate a packet wrapper.
//! The callback returns custody on the reverse ring and does not free last.
#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_platform::time::Duration;
use kithara_render::{
    PcmPacket,
    mock::{PacketRing, chunk},
};
use kithara_signal::{AudioSpec, SegmentId};
use kithara_test_utils::kithara;

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

#[kithara::test]
fn pool_prepare_is_distinct_from_packet_handoff() {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
    let mut ring = PacketRing::new(spec, Duration::from_secs(1), 2);
    let prepared = chunk(spec, SegmentId::FIRST, 0, 0, &[0.25, -0.25, 0.5, -0.5]);
    let pointer = prepared.samples.as_ptr();
    assert_no_alloc(|| ring.push(PcmPacket::Chunk(prepared)));
    let mut receiver = ring.receiver.take().expect("receiver");
    let packet = assert_no_alloc(|| receiver.pop().expect("prepared packet"));
    let PcmPacket::Chunk(held) = &packet else {
        panic!("PCM");
    };
    assert_eq!(held.samples.as_ptr(), pointer);
    assert_no_alloc(|| receiver.recycle(packet).expect("reverse custody"));
    let returned = ring.returned().expect("worker reclaim");
    let PcmPacket::Chunk(held) = returned else {
        panic!("PCM");
    };
    assert_eq!(held.samples.as_ptr(), pointer);
}

#[kithara::test]
fn callback_keeps_packet_custody_when_the_reverse_ring_is_full() {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
    let mut ring = PacketRing::new(spec, Duration::from_secs(1), 1);
    let mut receiver = ring.receiver.take().expect("receiver");
    receiver
        .recycle(PcmPacket::Chunk(chunk(
            spec,
            SegmentId::FIRST,
            0,
            0,
            &[0.5, -0.5],
        )))
        .expect("fill reverse ring");
    let held = chunk(spec, SegmentId::FIRST, 2, 2, &[0.25, -0.25]);
    let pointer = held.samples.as_ptr();
    let refused = assert_no_alloc(|| receiver.recycle(PcmPacket::Chunk(held)));
    let Err(PcmPacket::Chunk(kept)) = refused else {
        panic!("full reverse ring must keep the packet");
    };
    assert_eq!(kept.samples.as_ptr(), pointer);
    assert_eq!(&kept.samples[..], &[0.25, -0.25]);
}

#[kithara::test]
fn reused_packet_handoff_keeps_the_prepared_sample_buffer() {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
    let mut ring = PacketRing::new(spec, Duration::from_secs(1), 2);
    let prepared = chunk(spec, SegmentId::FIRST, 0, 0, &[0.25, -0.25]);
    let pointer = prepared.samples.as_ptr();
    assert_no_alloc(|| ring.push(PcmPacket::Chunk(prepared)));
    let mut receiver = ring.receiver.take().expect("receiver");
    let first = receiver.pop().expect("first handoff");
    receiver.recycle(first).expect("return");
    let returned = ring.returned().expect("reclaim");
    assert_no_alloc(|| ring.push(returned));
    let packet = assert_no_alloc(|| receiver.pop().expect("steady handoff"));
    let PcmPacket::Chunk(held) = packet else {
        panic!("PCM");
    };
    assert_eq!(held.samples.as_ptr(), pointer);
}
