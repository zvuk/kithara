use std::{collections::VecDeque, num::NonZeroU32};

use kithara_platform::time::Duration;
use kithara_resampler::rubato::RubatoBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout, Speakers};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};

use super::decoder::wrap;
use crate::{
    DecodeResult, Decoder, DecoderChunkOutcome, DecoderResamplerConfig, DecoderSeekOutcome,
};

struct LayoutSequence {
    chunks: VecDeque<AudioChunk>,
    spec: AudioSpec,
}

impl Decoder for LayoutSequence {
    fn duration(&self) -> Option<crate::DecoderDuration> {
        None
    }

    fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        Ok(match self.chunks.pop_front() {
            Some(chunk) => {
                self.spec = chunk.spec();
                DecoderChunkOutcome::Chunk(Box::new(chunk))
            }
            None => DecoderChunkOutcome::Eof,
        })
    }

    fn seek(&mut self, _: Duration) -> DecodeResult<DecoderSeekOutcome> {
        unreachable!("sequence is not seekable")
    }

    fn spec(&self) -> AudioSpec {
        self.spec
    }

    fn update_byte_len(&self, _: u64) {}
}

#[kithara::test]
fn channel_layout_src_flushes_each_same_count_format_before_next_pcm() {
    let pools = pools();
    let side = ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap();
    let layouts = [ChannelLayout::unspecified(2), ChannelLayout::STEREO, side];
    let rate = NonZeroU32::new(8_000).unwrap();
    let chunks = layouts
        .iter()
        .enumerate()
        .map(|(index, layout)| {
            let spec = AudioSpec::new(*layout, rate);
            let start = u64::try_from(index).unwrap() * 3;
            AudioChunk::new(
                AudioChunkInfo {
                    spec,
                    frames: 3,
                    frame_offset: start,
                    timestamp: spec.duration_for(start).unwrap(),
                    end_timestamp: spec.duration_for(start + 3).unwrap(),
                    ..AudioChunkInfo::default()
                },
                sample_buffer(&pools, &[0.25, 0.5, 0.25, 0.5, 0.25, 0.5]),
            )
        })
        .collect();
    let source = LayoutSequence {
        chunks,
        spec: AudioSpec::new(layouts[0], rate),
    };
    let config = DecoderResamplerConfig::builder()
        .backend(RubatoBackend::new())
        .target_sample_rate(NonZeroU32::new(48_000).unwrap())
        .build();
    let mut decoder = wrap(Box::new(source), Some(config), &pools).unwrap();
    let mut observed = Vec::new();
    loop {
        match decoder.next_chunk().unwrap() {
            DecoderChunkOutcome::Chunk(chunk) => {
                assert_eq!(chunk.spec().sample_rate.get(), 48_000);
                assert_eq!(chunk.frames(), 18);
                assert_eq!(
                    chunk.meta.source_geometry().unwrap().position_at(0),
                    Some(chunk.meta.timestamp)
                );
                observed.push(chunk.spec().layout);
            }
            DecoderChunkOutcome::Advanced | DecoderChunkOutcome::Pending(_) => continue,
            DecoderChunkOutcome::Eof => break,
        }
    }
    assert_eq!(observed, layouts);
}
