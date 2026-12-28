use std::collections::VecDeque;

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_signal::{AudioChunkInfo, SourceSpan};
use kithara_stretch::{ElasticError, ElasticLatency};
use num_traits::ToPrimitive;

use super::core::WarpRenderer;

#[derive(Default)]
struct UnityFade {
    original: usize,
    remaining: usize,
}

/// A bounded decoded-source window, shared by activation and backend replacement.
/// It contains history and lookahead, never independently scheduled output.
pub(in crate::render) struct SourceResidency {
    pub(in crate::render) end: Option<u64>,
    pub(in crate::render) origin: Option<u64>,
    pub(in crate::render) replacement: SampleBuffer,
    /// The tail a retiring engine drains into, with what still fades out of
    /// `replacement` blended in; it becomes `replacement` once complete.
    pub(in crate::render) next_replacement: SampleBuffer,
    pub(in crate::render) samples: SampleBuffer,
    pub(in crate::render) start: i64,
    pub(in crate::render) history_frames: usize,
    mappings: VecDeque<SourceSpan>,
    pub(in crate::render) offset: usize,
    pub(in crate::render) replacement_offset: usize,
    retained_frames: u64,
    unity_fade: UnityFade,
}

impl SourceResidency {
    /// Only the portion before the physical recording is known silence.
    pub(in crate::render) fn append(
        &mut self,
        meta: AudioChunkInfo,
        input: &[f32],
    ) -> Result<(), ElasticError> {
        let channels = usize::from(meta.spec.channels().max(1));
        let frames = input.len() / channels;
        if frames == 0 {
            return Ok(());
        }
        if self.end.is_none() {
            self.begin_at(meta, frames, channels)?;
        }
        let expected = self.end.ok_or(ElasticError::EmptySource)?;
        if expected != meta.frame_offset {
            return Err(ElasticError::DiscontinuousSource {
                expected: expected.to_f64().ok_or(ElasticError::SampleCountOverflow)?,
                actual: meta
                    .frame_offset
                    .to_f64()
                    .ok_or(ElasticError::SampleCountOverflow)?,
            });
        }
        self.make_room(input.len())?;
        self.samples
            .try_extend_from_slice(input)
            .map_err(|_| ElasticError::PoolCapacity)?;
        self.end = Some(
            expected
                .checked_add(u64::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)?)
                .ok_or(ElasticError::SampleCountOverflow)?,
        );
        Ok(())
    }

    fn begin_at(
        &mut self,
        meta: AudioChunkInfo,
        frames: usize,
        channels: usize,
    ) -> Result<(), ElasticError> {
        self.origin = Some(meta.frame_offset);
        let prefix = self
            .history_frames
            .min(usize::try_from(meta.frame_offset).unwrap_or(usize::MAX));
        self.start =
            i64::try_from(meta.frame_offset).map_err(|_| ElasticError::SampleCountOverflow)?;
        if meta.frame_offset == 0 {
            let history = self
                .history_frames
                .min(self.samples.capacity() / channels - frames);
            self.start = -i64::try_from(history).map_err(|_| ElasticError::SampleCountOverflow)?;
            self.samples
                .ensure_len(history * channels)
                .map_err(|_| ElasticError::PoolCapacity)?;
            self.samples.fill(0.0);
        } else if prefix == 0 {
            self.samples.clear();
        }
        self.end = Some(meta.frame_offset);
        Ok(())
    }

    pub(in crate::render) fn clear(&mut self) {
        self.samples.clear();
        self.unity_fade = UnityFade::default();
        self.replacement.clear();
        self.next_replacement.clear();
        self.replacement_offset = 0;
        self.start = 0;
        self.offset = 0;
        self.end = None;
        self.origin = None;
        self.mappings.clear();
        self.retained_frames = 0;
    }

    fn make_room(&mut self, samples: usize) -> Result<(), ElasticError> {
        if self.samples.len() + samples > self.samples.capacity() && self.offset > 0 {
            self.samples.copy_within(self.offset.., 0);
            self.samples.truncate(self.samples.len() - self.offset);
            self.offset = 0;
        }
        if self.samples.len() + samples > self.samples.capacity() {
            return Err(ElasticError::PoolCapacity);
        }
        Ok(())
    }

    pub(in crate::render) fn prepare<S: HasPool<f32>>(
        pools: &PoolRegion<S>,
        reusable: Option<Self>,
        history_frames: usize,
        resident_frames: usize,
        replacement_frames: usize,
        channels: usize,
    ) -> Result<Self, ElasticError> {
        let mut residency = if let Some(reusable) = reusable {
            reusable
        } else {
            let samples = |frames: usize| {
                frames
                    .checked_mul(channels)
                    .ok_or(ElasticError::SampleCountOverflow)
                    .and_then(|samples| WarpRenderer::<S>::prepare_buffer(pools, None, samples))
            };
            Self {
                end: None,
                origin: None,
                replacement: samples(replacement_frames)?,
                next_replacement: samples(replacement_frames)?,
                samples: samples(resident_frames)?,
                start: 0,
                history_frames,
                mappings: VecDeque::new(),
                offset: 0,
                replacement_offset: 0,
                retained_frames: 0,
                unity_fade: UnityFade::default(),
            }
        };
        let mapping_capacity = history_frames
            .checked_add(1)
            .ok_or(ElasticError::SampleCountOverflow)?;
        if residency.mappings.capacity() < mapping_capacity {
            residency
                .mappings
                .try_reserve(mapping_capacity - residency.mappings.len())
                .map_err(|_| ElasticError::PoolCapacity)?;
        }
        for (buffer, frames) in [
            (&mut residency.samples, resident_frames),
            (&mut residency.replacement, replacement_frames),
            (&mut residency.next_replacement, replacement_frames),
        ] {
            let length = buffer.len();
            buffer
                .ensure_len(
                    frames
                        .checked_mul(channels)
                        .ok_or(ElasticError::SampleCountOverflow)?,
                )
                .map_err(|_| ElasticError::PoolCapacity)?;
            buffer.shrink_to_fit();
            buffer.truncate(length);
        }
        residency.history_frames = history_frames;
        Ok(residency)
    }

    pub(in crate::render) fn range(
        &self,
        start: i64,
        end: impl TryInto<i64>,
        channels: usize,
    ) -> Result<std::ops::Range<usize>, ElasticError> {
        if start < self.start {
            return Err(ElasticError::SourceHistoryLost {
                requested: start,
                resident: self.start,
            });
        }
        let first = start
            .checked_sub(self.start)
            .and_then(|frames| usize::try_from(frames).ok())
            .and_then(|frames| frames.checked_mul(channels))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let first = first
            .checked_add(self.offset)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let last = end
            .try_into()
            .ok()
            .and_then(|end| end.checked_sub(self.start))
            .and_then(|frames| usize::try_from(frames).ok())
            .and_then(|frames| frames.checked_mul(channels))
            .ok_or(ElasticError::SampleCountOverflow)?;
        let last = last
            .checked_add(self.offset)
            .ok_or(ElasticError::SampleCountOverflow)?;
        if last > self.samples.len() || first > last {
            return Err(ElasticError::EnginePreparation(
                "required source is not resident",
            ));
        }
        Ok(first..last)
    }

    /// Source frames the residency must hold. History counts output frames;
    /// the maximum speed spans four source frames per output frame.
    /// Interpolation taps extend the window at both edges.
    pub(in crate::render) fn required_frames(
        history: usize,
        latency: ElasticLatency,
        source: usize,
    ) -> Result<usize, ElasticError> {
        const MAX_SOURCE_FRAMES_PER_OUTPUT: usize = 4;

        let history = history
            .checked_mul(MAX_SOURCE_FRAMES_PER_OUTPUT)
            .ok_or(ElasticError::SampleCountOverflow)?;
        latency
            .first()
            .checked_add(latency.second())
            .and_then(|lead| lead.checked_mul(crate::consts::LEAD_HISTORY_FACTOR))
            .and_then(|lead| lead.checked_add(history))
            .and_then(|frames| frames.checked_add(source))
            .and_then(|frames| frames.checked_add(2 * crate::consts::SOURCE_RADIUS))
            .ok_or(ElasticError::SampleCountOverflow)
    }
}

mod replacement {
    use std::{mem, num::NonZeroUsize};

    use kithara_dsp::crossfade_linear;
    use kithara_stretch::ElasticError;

    use super::{SourceResidency, UnityFade};

    impl SourceResidency {
        /// Fade `output` in from the retired engine's tail, continuing where the
        /// previous output left the fade.
        pub(in crate::render) fn blend_replacement(
            &mut self,
            output: &mut [f32],
            channels: usize,
        ) -> Result<(), ElasticError> {
            let played = self.mix_replacement(output, channels)?;
            self.unity_fade.remaining = self.unity_fade.remaining.saturating_sub(played);
            if self.replacement.is_empty() || self.unity_fade.remaining == 0 {
                self.unity_fade = UnityFade::default();
            }
            Ok(())
        }

        /// A fold mixes future samples. Only playback consumes the unity fade.
        fn mix_replacement(
            &mut self,
            output: &mut [f32],
            channels: usize,
        ) -> Result<usize, ElasticError> {
            let channels = NonZeroUsize::new(channels).ok_or(ElasticError::SampleCountOverflow)?;
            let outgoing = self
                .replacement
                .get(self.replacement_offset..)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let processed = crossfade_linear(
                outgoing,
                output,
                channels,
                self.replacement_offset / channels + 1,
                (self.replacement.len() / channels).max(1),
            );
            self.replacement_offset += processed * channels.get();
            if self.replacement_offset == self.replacement.len() {
                self.replacement.clear();
                self.replacement_offset = 0;
            }
            Ok(processed)
        }

        pub(in crate::render::renderer) fn record_unity_fade(&mut self, channels: usize) {
            let frames = self.next_replacement.len() / channels;
            self.unity_fade.original = self.unity_fade.original.max(frames);
            self.unity_fade.remaining = self.unity_fade.remaining.max(frames);
        }

        /// Bound the full interval from unity, including phase accumulated before
        /// the retarget. A prior fold can contain both dry and wet samples.
        pub(in crate::render::renderer) fn limit_unity_fade(&mut self, limit: usize) {
            if self.unity_fade.original > limit {
                self.replacement.clear();
                self.replacement_offset = 0;
                self.unity_fade = UnityFade::default();
            }
        }

        /// Make the folded continuation the replacement; an empty one leaves the
        /// fade under way running.
        pub(in crate::render) fn finish_fold(&mut self) {
            if self.next_replacement.is_empty() {
                return;
            }
            mem::swap(&mut self.replacement, &mut self.next_replacement);
            self.next_replacement.clear();
            self.replacement_offset = 0;
        }

        /// Append one chunk of a retired side's continuation to
        /// `next_replacement`, with what still fades out of `replacement` blended
        /// in under its own fade. Returns the frames appended.
        pub(in crate::render) fn fold_supply(
            &mut self,
            supply: &mut [f32],
            channels: usize,
        ) -> Result<usize, ElasticError> {
            if self.next_replacement.len() + supply.len() > self.next_replacement.capacity() {
                return Err(ElasticError::PoolCapacity);
            }
            self.mix_replacement(supply, channels)?;
            self.next_replacement
                .try_extend_from_slice(supply)
                .map_err(|_| ElasticError::PoolCapacity)?;
            Ok(supply.len() / channels)
        }

        /// Whether the replacement holds a fold nothing has played yet.
        pub(in crate::render) fn fold_unplayed(&self) -> bool {
            !self.replacement.is_empty() && self.replacement_offset == 0
        }
    }
}

mod history {
    use std::num::NonZeroU128;

    use kithara_signal::{AudioChunkInfo, SourceSpan};
    use kithara_stretch::ElasticError;

    use super::SourceResidency;

    impl SourceResidency {
        /// Source position `before` committed output frames behind the frontier.
        pub(in crate::render) fn history_position(
            &self,
            mut before: u64,
        ) -> Option<(u128, NonZeroU128)> {
            for span in self.mappings.iter().rev() {
                if before <= span.output_frames() {
                    return span.source_ratio_at(span.output_frames() - before);
                }
                before -= span.output_frames();
            }
            None
        }

        pub(in crate::render) fn remember_mapping(
            &mut self,
            span: SourceSpan,
        ) -> Result<(), ElasticError> {
            if let Some(previous) = self.mappings.back_mut()
                && let Some(joined) = previous.followed_by(span)
            {
                *previous = joined;
            } else {
                if self.mappings.len() == self.mappings.capacity() {
                    return Err(ElasticError::PoolCapacity);
                }
                self.mappings.push_back(span);
            }
            self.retained_frames = self
                .retained_frames
                .checked_add(span.output_frames())
                .ok_or(ElasticError::SampleCountOverflow)?;
            let limit = u64::try_from(self.history_frames)
                .map_err(|_| ElasticError::SampleCountOverflow)?;
            if limit == 0 {
                self.mappings.clear();
                self.retained_frames = 0;
                return Ok(());
            }
            while self.retained_frames > limit {
                let excess = self.retained_frames - limit;
                let Some(front) = self.mappings.front_mut() else {
                    break;
                };
                let frames = front.output_frames();
                if frames <= excess {
                    self.mappings.pop_front();
                    self.retained_frames -= frames;
                } else {
                    *front = front
                        .for_output_range(excess..frames)
                        .ok_or(ElasticError::SampleCountOverflow)?;
                    self.retained_frames -= excess;
                    break;
                }
            }
            Ok(())
        }

        pub(in crate::render) fn retain_from(&mut self, source: u64, channels: usize) {
            let mut first = i64::try_from(source)
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(self.history_frames).unwrap_or(i64::MAX));
            let history = u64::try_from(self.history_frames).unwrap_or(u64::MAX);
            let mapped = match self.history_position(history) {
                Some(position) => Some(position),
                None => self
                    .mappings
                    .front()
                    .and_then(|span| span.source_ratio_at(0)),
            };
            if let Some((numerator, denominator)) = mapped {
                let source = i64::try_from(numerator / denominator).unwrap_or(i64::MAX);
                first = first.min(source.saturating_sub(
                    i64::try_from(crate::consts::SOURCE_RADIUS).unwrap_or(i64::MAX),
                ));
            }
            let remove = usize::try_from(first.saturating_sub(self.start).max(0))
                .unwrap_or(usize::MAX)
                .saturating_mul(channels)
                .min(self.samples.len().saturating_sub(self.offset));
            self.offset += remove;
            self.start = self
                .start
                .saturating_add(i64::try_from(remove / channels).unwrap_or(i64::MAX));
        }

        pub(in crate::render) fn retain_manual(
            &mut self,
            mut meta: AudioChunkInfo,
            input: &[f32],
            frontier: Option<u64>,
        ) -> Result<(), ElasticError> {
            let channels = usize::from(meta.spec.channels().max(1));
            if let Some(frontier) = frontier {
                self.retain_from(frontier, channels);
            }
            let frames = input.len() / channels;
            let skip = frames.saturating_sub(self.samples.capacity() / channels);
            if self.end.is_some_and(|end| end != meta.frame_offset) {
                self.clear();
            }
            if skip > 0 {
                self.samples.clear();
                self.offset = 0;
                meta.frame_offset = meta
                    .frame_offset
                    .saturating_add(u64::try_from(skip).unwrap_or(u64::MAX));
                self.start = i64::try_from(meta.frame_offset)
                    .map_err(|_| ElasticError::SampleCountOverflow)?;
                self.end = Some(meta.frame_offset);
            }
            self.append(meta, &input[skip * channels..])
        }
    }
}
