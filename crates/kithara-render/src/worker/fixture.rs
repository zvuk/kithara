use kithara_command::ChannelConfig;
use kithara_test_utils::{bufpool, bufpool::TestPools};
use kithara_warp::{Warp, WarpConfig};

#[cfg(test)]
use super::PcmPacket;
use super::{DecoderNode, PcmReceiver};

#[cfg(test)]
pub(crate) fn terminal_ring(
    blocking: bool,
    spec: kithara_signal::AudioSpec,
) -> (PcmReceiver, impl FnMut(PcmPacket) -> Result<(), PcmPacket>) {
    let (receiver, mut producer) = super::reader::packet_fixture(blocking, spec);
    (receiver, move |packet| {
        let result = producer.push(packet);
        producer.signal();
        result
    })
}

/// Creates a decoder node with an empty effect chain and terminal packet ring.
///
/// # Panics
/// Panics if fixture pools or the empty effect drain cannot be allocated.
pub fn terminal_node<T>(
    source: T,
    spec: kithara_signal::AudioSpec,
    blocking: bool,
) -> (
    DecoderNode<T, TestPools>,
    PcmReceiver,
    kithara_command::Sender<crate::LaneProtocol>,
)
where
    T: kithara_audio::AudioSource<Chunk = kithara_signal::AudioChunk>,
{
    let pools = bufpool::pools();
    let (receiver, producer) = super::reader::mock::packet_fixture(blocking, spec);
    let (sender, inbox) = kithara_command::channel(ChannelConfig::builder().build());
    let config = WarpConfig::builder().build();
    let renderer = Warp::new((), &config).renderer(spec, pools.clone());
    let warp = crate::WarpSource::new(
        source,
        renderer,
        spec,
        pools.clone(),
        crate::LaneSetup {
            inbox,
            preload_chunks: std::num::NonZeroUsize::MIN,
            declick: crate::consts::DEFAULT_DECLICK,
        },
    );
    let node = DecoderNode::new(
        warp,
        producer,
        None,
        kithara_signal::AudioChunkInfo {
            spec,
            ..Default::default()
        },
        None,
        pools,
        None,
    );
    (node, receiver, sender)
}
