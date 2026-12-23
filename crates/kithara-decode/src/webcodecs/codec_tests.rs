use kithara_platform::tokio::sync::mpsc::unbounded_channel;
use kithara_test_utils::kithara;

use super::*;
use crate::test_pools::{TestPools, pools, sample_buffer};

fn codec() -> (WebCodecsCodec<TestPools>, mpsc::Sender<HostOut>) {
    let pools = pools();
    let spec = checked_audio_spec(ChannelLayout::unspecified(2), 48_000, "test").expect("spec");
    let (tx, out) = mpsc::channel();
    let (cmd, _) = unbounded_channel();
    (
        WebCodecsCodec {
            spec,
            pools,
            out,
            cmd,
            input_spec: spec,
            input_codec: AudioCodec::AacLc,
            config: CodecConfig {
                codec_string: "mp4a.40.2",
                description: None,
                channels: 2,
                sample_rate: 48_000,
            },
            track_info: DecoderTrackInfo::default(),
            declared_gapless: None,
            decoded_pts: Duration::ZERO,
            eof_draining: false,
            eof_flushed: false,
            decoder_id: 1,
            generation: 0,
        },
        tx,
    )
}

fn pcm(codec: &WebCodecsCodec<TestPools>) -> HostOut {
    HostOut::Pcm {
        interleaved: sample_buffer(&codec.pools, &[0.25, -0.5]),
        channels: 1,
        frames: 2,
        sample_rate: 44_100,
        generation: codec.generation,
        pts: Duration::from_secs(2),
    }
}

#[kithara::test]
#[case::poll(ReceiveMode::Poll)]
#[case::drain(ReceiveMode::Drain)]
fn configured_output_preserves_pcm_for_each_receive_policy(#[case] mode: ReceiveMode) {
    let (mut codec, tx) = codec();
    tx.send(HostOut::Configured {
        channels: 1,
        sample_rate: 44_100,
        generation: codec.generation,
    })
    .expect("configure reply");
    tx.send(pcm(&codec)).expect("PCM reply");
    let mut out = sample_buffer(&codec.pools, &[9.0]);
    let frames = codec.receive_output(&mut out, mode).expect("configuration");
    assert_eq!(codec.spec.channels(), 1);
    assert_eq!(codec.spec.sample_rate.get(), 44_100);
    if mode == ReceiveMode::Poll {
        assert_eq!(frames, 0);
        assert!(out.is_empty());
        assert_eq!(
            codec.receive_output(&mut out, mode).expect("retained PCM"),
            2
        );
    } else {
        assert_eq!(frames, 2);
    }
    assert_eq!(out.as_ref(), &[0.25, -0.5]);
    assert_eq!(codec.decoded_pts, Duration::from_secs(2));
}

#[kithara::test]
#[case::poll(ReceiveMode::Poll)]
#[case::drain(ReceiveMode::Drain)]
fn flushed_output_ends_only_the_eof_drain(#[case] mode: ReceiveMode) {
    let (mut codec, tx) = codec();
    tx.send(HostOut::Flushed {
        generation: codec.generation,
    })
    .expect("flush reply");
    tx.send(pcm(&codec)).expect("PCM reply");
    let mut out = sample_buffer(&codec.pools, &[9.0]);
    let frames = codec.receive_output(&mut out, mode).expect("flush event");
    if mode == ReceiveMode::Drain {
        assert_eq!(frames, 0);
        assert!(codec.eof_flushed);
        assert!(out.is_empty());
        assert_eq!(
            codec
                .receive_output(&mut out, ReceiveMode::Poll)
                .expect("retained PCM"),
            2
        );
    } else {
        assert_eq!(frames, 2);
        assert!(!codec.eof_flushed);
    }
    assert_eq!(out.as_ref(), &[0.25, -0.5]);
}

#[kithara::test]
fn empty_output_is_pending_for_poll_and_an_error_for_drain() {
    let (codec, _tx) = codec();
    for first in [true, false] {
        assert!(
            codec
                .recv_next(ReceiveMode::Poll, Instant::now(), first)
                .expect("empty poll")
                .is_none()
        );
        let error = codec
            .recv_next(ReceiveMode::Drain, Instant::now(), first)
            .expect_err("unfinished flush");
        let DecodeError::Backend { source } = error else {
            panic!("typed flush failure");
        };
        assert!(matches!(
            source.downcast_ref::<WebCodecsError>(),
            Some(WebCodecsError::FlushTimeout { generation: 0 })
        ));
    }
}
