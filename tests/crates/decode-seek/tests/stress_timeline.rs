use std::io::Cursor;

use kithara::{
    decode::{DecoderConfig, DecoderDuration, DecoderFactory},
    platform::time::Duration,
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use kithara_test_fixtures::fixtures::stress_wav;
use kithara_test_utils::Xorshift64;
use num_traits::AsPrimitive;

use crate::common::test_defaults::SawWav;

#[kithara::test(timeout(Duration::from_secs(30)), hang_timeout_secs(1), platform = all)]
fn stress_seeks_preserve_timeline_integrity(stress_wav: &'static [u8]) {
    const SEEK_ITERATIONS: usize = 200;
    const CHUNKS_PER_BURST: usize = 5;

    let wav_data = stress_wav;
    let cursor = Cursor::new(wav_data);

    let mut decoder = DecoderFactory::create_with_probe(
        cursor,
        Some("wav"),
        DecoderConfig::<kithara::resampler::NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .build(),
    )
    .unwrap();

    let Some(DecoderDuration::RawLength(total_duration)) = decoder.duration() else {
        panic!("the stress WAV must declare its raw PCM span length");
    };
    let total_secs = total_duration.as_secs_f64();

    let mut rng = Xorshift64::new(0xdead_beef_cafe_1337);
    let mut successful_seeks = 0u64;

    for i in 0..SEEK_ITERATIONS {
        let max_seek = (total_secs - 0.5).max(0.1);
        let seek_secs = rng.range_f64(0.01, max_seek);
        let seek_pos = Duration::from_secs_f64(seek_secs);

        decoder.seek(seek_pos).unwrap_or_else(|e| {
            panic!("seek #{i} to {seek_secs:.4}s failed: {e}");
        });

        let expected_frame =
            num_traits::cast::<f64, u64>(seek_secs * f64::from(SawWav::DEFAULT.sample_rate))
                .unwrap_or(u64::MAX);

        let mut prev_frame_end: Option<u64> = None;

        for j in 0..CHUNKS_PER_BURST {
            let chunk = match decoder.next_chunk() {
                Ok(kithara::decode::DecoderChunkOutcome::Chunk(c)) => c,
                Ok(
                    kithara::decode::DecoderChunkOutcome::Advanced
                    | kithara::decode::DecoderChunkOutcome::Pending(_),
                ) => continue,
                Ok(kithara::decode::DecoderChunkOutcome::Eof) => break,
                Err(e) => panic!("next_chunk failed at seek #{i}, burst #{j}: {e}"),
            };

            let meta = chunk.meta;

            assert_eq!(meta.spec.sample_rate.get(), SawWav::DEFAULT.sample_rate);
            assert_eq!(meta.spec.channels(), 2);

            if j == 0 {
                let diff = (meta.frame_offset as i64 - expected_frame as i64).unsigned_abs();
                assert!(
                    diff < 4096,
                    "seek #{i}: frame_offset {} too far from expected {} (diff {})",
                    meta.frame_offset,
                    expected_frame,
                    diff
                );
            }

            let frame_offset: f64 = meta.frame_offset.as_();
            let expected_ts =
                Duration::from_secs_f64(frame_offset / f64::from(meta.spec.sample_rate.get()));
            let ts_diff = meta.timestamp.abs_diff(expected_ts);
            assert!(
                ts_diff < Duration::from_millis(1),
                "seek #{i}, burst #{j}: timestamp drift {ts_diff:?}"
            );

            if let Some(prev_end) = prev_frame_end {
                assert_eq!(
                    meta.frame_offset, prev_end,
                    "seek #{i}, burst #{j}: frame_offset gap: expected {prev_end}, got {}",
                    meta.frame_offset
                );
            }

            assert_eq!(meta.segment_index, None);
            assert_eq!(meta.variant_index, None);
            assert_eq!(meta.segment.get(), 0);

            prev_frame_end = Some(meta.frame_offset + chunk.frames() as u64);
        }

        successful_seeks += 1;
    }

    assert_eq!(
        successful_seeks, SEEK_ITERATIONS as u64,
        "not all seek iterations completed"
    );
}
