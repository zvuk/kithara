use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash as _, Hasher as _},
};

use kithara_ui::render::{ReadValue, WaveformView};

/// Full input identity with separate evidence for waveform bucket motion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Reading {
    full: u64,
    buckets: Option<u64>,
}

impl Reading {
    pub(crate) fn buckets_moved(self, after: Self) -> bool {
        self.buckets
            .zip(after.buckets)
            .is_some_and(|(before, after)| before != after)
    }

    pub(crate) fn of(value: ReadValue<'_>) -> Option<Self> {
        let mut hasher = DefaultHasher::new();
        let mut bucket_digest = None;
        match value {
            ReadValue::Scalar(value) => value.to_bits().hash(&mut hasher),
            ReadValue::Waveform(view) => {
                let WaveformView {
                    buckets,
                    bands,
                    unready,
                    beats,
                    cues,
                    downbeats,
                    bpm,
                    r#loop: loop_range,
                    revision,
                } = view;
                (
                    bands,
                    revision,
                    bpm.map(f32::to_bits),
                    loop_range.map(|range| range.map(f32::to_bits)),
                )
                    .hash(&mut hasher);
                let mut bucket_hasher = DefaultHasher::new();
                for target in [&mut hasher, &mut bucket_hasher] {
                    buckets.len().hash(target);
                    for bucket in buckets {
                        (bucket.left, bucket.right).hash(target);
                    }
                }
                bucket_digest = Some(bucket_hasher.finish());
                for marks in [beats, cues, downbeats] {
                    marks.len().hash(&mut hasher);
                    for mark in marks {
                        mark.to_bits().hash(&mut hasher);
                    }
                }
                unready.len().hash(&mut hasher);
                for range in unready {
                    range.map(f32::to_bits).hash(&mut hasher);
                }
            }
            _ => return None,
        }
        Some(Self {
            full: hasher.finish(),
            buckets: bucket_digest,
        })
    }
}
