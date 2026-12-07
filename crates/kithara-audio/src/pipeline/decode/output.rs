use kithara_events::DeferredBus;
use kithara_signal::{AudioChunk, AudioSpec};

use crate::{AudioEvent, AudioLaneEvent};

#[derive(Default)]
pub(crate) struct DecodedOutput {
    spec: Option<AudioSpec>,
    chunks: u64,
    samples: u64,
}

impl DecodedOutput {
    pub(crate) const fn stats(&self) -> (u64, u64) {
        (self.chunks, self.samples)
    }

    pub(crate) fn track(&mut self, chunk: &AudioChunk, emit: Option<&DeferredBus<AudioLaneEvent>>) {
        self.chunks += 1;
        self.samples += chunk.samples.len() as u64;
        if self.chunks == 1 {
            if let Some(emit) = emit {
                emit.enqueue(AudioEvent::FormatDetected { spec: chunk.spec() });
            }
            self.spec = Some(chunk.spec());
        }
        if let Some(old) = self.spec
            && old != chunk.spec()
        {
            if let Some(emit) = emit {
                emit.enqueue(AudioEvent::FormatChanged {
                    old,
                    new: chunk.spec(),
                });
            }
            self.spec = Some(chunk.spec());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_events::EventBus;
    use kithara_signal::{AudioChunkInfo, ChannelLayout, Speakers};
    use kithara_test_utils::{
        bufpool::{pools, sample_buffer},
        kithara,
    };

    use super::*;

    #[kithara::test]
    fn channel_layout_notifications_precede_affected_pcm() {
        let pool = pools();
        let emit = DeferredBus::new(EventBus::new(8), 8);
        let mut output = DecodedOutput::default();
        let side = ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap();
        let layouts = [ChannelLayout::unspecified(2), ChannelLayout::STEREO, side];
        let mut previous = None;
        for layout in layouts {
            let spec = AudioSpec::new(layout, NonZeroU32::new(48_000).unwrap());
            let chunk = AudioChunk::new(
                AudioChunkInfo {
                    spec,
                    frames: 2,
                    ..AudioChunkInfo::default()
                },
                sample_buffer(&pool, &[0.25, 0.5, 0.75, 1.0]),
            );
            output.track(&chunk, Some(&emit));
            let mut observed = false;
            emit.flush_map::<AudioEvent, _>(|event| {
                let AudioLaneEvent::Audio(event) = event else {
                    panic!("audio format event");
                };
                match event {
                    AudioEvent::FormatDetected { spec: actual } => {
                        assert!(previous.is_none());
                        assert_eq!(actual, spec);
                    }
                    AudioEvent::FormatChanged { old, new } => {
                        assert_eq!(Some(old), previous);
                        assert_eq!(new, spec);
                    }
                    _ => panic!("format event"),
                }
                observed = true;
                event
            });
            assert!(observed, "new format must be queued before PCM is offered");
            assert_eq!(output.spec, Some(chunk.spec()));
            previous = Some(spec);
        }
    }
}
