use kithara_signal::Sample;
use kithara_test_fixtures::unit_fixtures::{aac_init, aac_segment};
use kithara_test_utils::{bufpool::pools_with_budget, kithara};

use super::*;
use crate::{
    fmp4::parsing::{parse_init, parse_segment_frames},
    test_pools::pools,
};

#[kithara::test(platform = android)]
fn pcm16_append_preserves_prefix_and_ignores_odd_bytes() {
    let region = pools();
    let mut output = region.get::<f32>();
    output.ensure_len(2).unwrap();
    output.copy_from_slice(&[-0.0, 0.75]);
    append_pcm16(&[0, 128, 255, 127, 0, 0, 0xff], &mut output).unwrap();
    assert_eq!(output[0].to_bits(), (-0.0_f32).to_bits());
    assert_eq!(&output[1..], &[0.75, -1.0, 32767.0 / 32768.0, 0.0]);
    let before = output.to_vec();
    append_pcm16(&[], &mut output).unwrap();
    append_pcm16(&[0xff], &mut output).unwrap();
    assert_eq!(&*output, before);
}

#[kithara::test(platform = android)]
fn pcm16_native_append_preserves_codes_and_rejects_format_changes() {
    use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot, VecKey};

    #[derive(Pool)]
    struct NativePools {
        signed: PoolSlot<VecKey<Sample<i16>, 8>>,
    }

    let region = NativePools::builder(OverallBudget(8192))
        .signed(PoolConfig::builder().max_buffers(8).build())
        .build()
        .expect("PCM16 pool");
    let mut output = region.get::<VecKey<Sample<i16>, 8>>();
    let bytes = [0x34, 0x12, 0xcc, 0xed, 0x00, 0x80, 0xff, 0x7f, 0x00, 0x00];
    output
        .append_encoded(AndroidPcmEncoding::Pcm16, &bytes)
        .expect("PCM16");
    assert!(output.append_encoded(AndroidPcmEncoding::Float, &[0; 4]).is_err());
    assert!(output.append_encoded(AndroidPcmEncoding::Pcm16, &[0; 3]).is_err());
    assert_eq!(
        output.iter().copied().map(Sample::get).collect::<Vec<_>>(),
        [0x1234, -0x1234, i16::MIN, i16::MAX, 0]
    );
}

#[kithara::test(platform = android)]
fn pcm16_append_refusal_preserves_admitted_samples() {
    let region = pools_with_budget(64);
    let mut output = region.get::<f32>();
    append_pcm16(&[0, 32, 0, 64], &mut output).unwrap();
    let before = output.to_vec();
    assert!(append_pcm16(&[0; 256], &mut output).is_err());
    assert_eq!(&*output, before);
}

#[kithara::test(native, platform = android, timeout(Long))]
fn pcm16_admission_failure_releases_native_output(aac_init: Vec<u8>, aac_segment: Vec<u8>) {
    let region = pools();
    let init = parse_init(&aac_init, &region).unwrap();
    let packets = parse_segment_frames(&init, &aac_segment).unwrap();
    let track = TrackInfo {
        packet_tick: Duration::ZERO,
        codec: init.codec,
        sample_rate: init.sample_rate,
        channels: init.channels,
        extra_data: init.config.as_ref().to_vec(),
        duration: None,
        gapless: init.gapless,
    };
    let mut codec = AndroidCodec::open_with_config(&track).unwrap();
    let refused = pools_with_budget(0);
    let mut output = refused.get::<f32>();
    let mut released = 0;
    for (index, packet) in packets.iter().cycle().take(32).enumerate() {
        let mut input = codec
            .codec
            .dequeue_input_buffer(1_000_000)
            .unwrap()
            .expect("input");
        input.data_mut()[..packet.size]
            .copy_from_slice(&aac_segment[packet.offset..packet.offset + packet.size]);
        codec
            .codec
            .queue_input_buffer(QueueInput {
                index: input.index,
                size: packet.size,
                presentation_time_us: i64::try_from(index * 20_000).unwrap(),
                flags: 0,
            })
            .unwrap();
        loop {
            match codec.codec.dequeue_output_buffer(100_000).unwrap() {
                DequeueOutput::TryAgainLater => break,
                DequeueOutput::OutputFormatChanged(format) => {
                    codec.apply_output_format(&format).unwrap();
                }
                DequeueOutput::Output(buffer) => {
                    assert!(matches!(codec.pcm_encoding, AndroidPcmEncoding::Pcm16));
                    if buffer.data().is_empty() {
                        codec.receive_output(&buffer, &mut output).unwrap();
                        continue;
                    }
                    assert!(codec.receive_output(&buffer, &mut output).is_err());
                    assert!(output.is_empty());
                    released += 1;
                }
            }
        }
    }
    assert!(
        released > 16,
        "refusal must keep draining beyond the codec buffer count"
    );
}
