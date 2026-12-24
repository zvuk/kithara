#![cfg(not(target_arch = "wasm32"))]

use std::{future::Future, num::NonZeroU32};

use kithara::{
    play::{DeckMixerConfig, DeckSnapshot, Position},
    signal::AudioSpec,
};

pub(super) const SAMPLE_RATE: u32 = 44_100;
pub(super) const BLOCK_FRAMES: usize = 512;
pub(super) const MAX_BLOCKS: usize = 1024;

pub(super) async fn assert_first_pcm<F: Future<Output = Vec<f32>>>(
    render: impl Fn() -> F,
    snapshot: impl Fn() -> DeckSnapshot,
    wav: &[u8],
    target: Position,
) -> Position {
    let spec = AudioSpec::stereo(NonZeroU32::new(SAMPLE_RATE).expect("sample rate"));
    let target_frame = spec.frame_at(target).expect("target frame");
    for _ in 0..MAX_BLOCKS {
        let block = render().await;
        if !block.iter().any(|sample| sample.abs() > 0.0) {
            let observed = snapshot().slots.iter().find_map(|slot| slot.mark);
            if let Some(mark) = observed {
                assert!(
                    spec.frame_at(mark.position).expect("observed frame") >= target_frame,
                    "a superseded seek must not present its position before the newest target"
                );
            }
            continue;
        }
        let deck = snapshot();
        let slot = deck
            .slots
            .iter()
            .find(|slot| slot.mark.is_some())
            .expect("presented source mark");
        let mark = slot.mark.expect("presented source mark");
        assert_eq!(mark.lane.frame, BLOCK_FRAMES as u64, "first sounding block");
        let declick = DeckMixerConfig::default()
            .declick_frames(spec.sample_rate)
            .get();
        assert!(
            declick < BLOCK_FRAMES,
            "the first block includes unfaded PCM"
        );
        let target_frame = usize::try_from(target_frame).expect("fixture target");
        assert_pcm(&block, wav, target_frame, declick);
        assert_eq!(
            spec.frame_at(mark.position)
                .expect("presented source frame"),
            u64::try_from(target_frame + BLOCK_FRAMES).expect("presented frame"),
            "the first PCM must begin at the newest supplied target"
        );
        let next = render().await;
        assert!(next.iter().any(|sample| sample.abs() > 0.0));
        assert_pcm(&next, wav, target_frame + BLOCK_FRAMES, 0);
        let deck = snapshot();
        let continued = deck
            .slots
            .iter()
            .find_map(|slot| slot.mark)
            .expect("continued source mark");
        assert_eq!(
            spec.frame_at(continued.position)
                .expect("continued source frame"),
            u64::try_from(target_frame + 2 * BLOCK_FRAMES).expect("continued frame")
        );
        return continued.position;
    }
    panic!("a play issued before load must produce PCM");
}

fn assert_pcm(block: &[f32], wav: &[u8], start: usize, skip: usize) {
    for (frame, samples) in block.as_chunks::<2>().0.iter().enumerate().skip(skip) {
        let source_frame = start + frame;
        for (channel, actual) in samples.iter().enumerate() {
            let offset = 44 + (source_frame * 2 + channel) * size_of::<i16>();
            let expected = f32::from(i16::from_le_bytes(
                wav[offset..offset + 2].try_into().expect("fixture sample"),
            )) / 32_768.0;
            assert!(
                (actual - expected).abs() <= 1.0 / 32_768.0,
                "PCM differs at source frame {source_frame}: {actual} != {expected}"
            );
        }
    }
}
