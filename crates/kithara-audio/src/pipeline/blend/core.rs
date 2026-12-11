use std::num::NonZeroUsize;

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use kithara_dsp::crossfade_linear;
use kithara_signal::{AudioChunk, AudioSpec};

use crate::consts;

enum JoinState {
    Steady,
    /// Ramp counters are `u16` so the per-frame gain is an exact
    /// [`f32::from`] conversion: at 20 ms the ramp is under 4 000 frames even
    /// at 192 kHz, and the saturating conversion pins the pathological case.
    Active {
        frame: u16,
        frames: u16,
    },
}

pub(crate) struct GaplessBlender {
    active: AudioSpec,
    prepared: AudioSpec,
    join: JoinState,
    outgoing: SampleBuffer,
    prepared_outgoing: SampleBuffer,
}

impl GaplessBlender {
    pub(crate) fn new<S>(active: AudioSpec, pools: &PoolRegion<S>) -> Result<Self, PoolError>
    where
        S: HasPool<f32>,
    {
        let samples = join_samples(active);
        let outgoing = pools.get_with_len::<f32>(samples)?;
        let prepared_outgoing = pools.get_with_len::<f32>(samples)?;
        Ok(Self {
            active,
            join: JoinState::Steady,
            outgoing,
            prepared: active,
            prepared_outgoing,
        })
    }

    fn apply_join(&mut self, chunk: &mut AudioChunk) {
        let JoinState::Active { frame, frames } = &mut self.join else {
            return;
        };
        let channels =
            NonZeroUsize::new(usize::from(chunk.spec().channels())).unwrap_or(NonZeroUsize::MIN);
        let outgoing_start = usize::from(*frame).saturating_mul(channels.get());
        let outgoing_end = usize::from(*frames).saturating_mul(channels.get());
        let processed = crossfade_linear(
            &self.outgoing[outgoing_start..outgoing_end],
            &mut chunk.samples,
            channels,
            usize::from(*frame),
            usize::from(*frames),
        );
        let processed = u16::try_from(processed).unwrap_or(u16::MAX);
        *frame = frame.saturating_add(processed);
        if *frame >= *frames {
            self.join = JoinState::Steady;
            kithara_test_macros::probe_event!(
                gapless_join_completed,
                variant = chunk.meta.variant_index,
                end_ns = chunk
                    .meta
                    .source_geometry()
                    .and_then(|span| span.position_at(u64::from(chunk.meta.frames)))
                    .and_then(|end| u64::try_from(end.as_nanos()).ok()),
            );
        }
        kithara_test_macros::probe_event!(
            audio_join_processed,
            source_start = chunk.meta.frame_offset,
            frames = u64::from(processed),
            remaining = match &self.join {
                JoinState::Steady => 0,
                JoinState::Active { frame, frames } => u64::from(frames.saturating_sub(*frame)),
            }
        );
    }

    #[cfg(test)]
    pub(super) fn buffer_capacities(&self) -> (usize, usize) {
        (self.outgoing.capacity(), self.prepared_outgoing.capacity())
    }

    pub(crate) fn commit_join(&mut self) {
        self.swap_prepared();
        self.join = JoinState::Active {
            frame: 0,
            frames: join_frames(self.active),
        };
    }

    pub(crate) const fn is_steady(&self) -> bool {
        matches!(self.join, JoinState::Steady)
    }

    pub(crate) fn join_frame_count(spec: AudioSpec) -> u64 {
        u64::from(join_frames(spec))
    }

    pub(crate) fn prepare_active(&mut self, active: AudioSpec) -> Result<(), PoolError> {
        self.prepared_outgoing.clear();
        self.prepared_outgoing.ensure_len(join_samples(active))?;
        self.prepared = active;
        Ok(())
    }

    pub(crate) fn prepare_join(&mut self, copy_outgoing: impl FnOnce(&mut [f32]) -> bool) -> bool {
        if !self.is_steady() || self.active != self.prepared {
            return false;
        }
        copy_outgoing(&mut self.prepared_outgoing)
    }

    pub(crate) fn process_active(&mut self, mut chunk: AudioChunk) -> AudioChunk {
        debug_assert_eq!(chunk.spec(), self.active);
        self.apply_join(&mut chunk);
        chunk
    }

    pub(crate) fn replace_active(&mut self, active: AudioSpec) {
        if self.active == active {
            self.active = active;
            self.join = JoinState::Steady;
            return;
        }
        self.prepared = active;
        self.swap_prepared();
        self.join = JoinState::Steady;
    }

    pub(crate) const fn reset(&mut self) {
        self.join = JoinState::Steady;
    }

    const fn swap_prepared(&mut self) {
        std::mem::swap(&mut self.active, &mut self.prepared);
        std::mem::swap(&mut self.outgoing, &mut self.prepared_outgoing);
    }

    pub(crate) fn sync_active(&mut self, active: AudioSpec) -> Result<(), PoolError> {
        if self.active != active {
            self.outgoing.clear();
            self.outgoing.ensure_len(join_samples(active))?;
            self.active = active;
            self.join = JoinState::Steady;
        }
        Ok(())
    }

    delegate::delegate! {
        to self {
            #[expr(self.active)]
            pub(crate) const fn spec(&self) -> AudioSpec;
        }
    }
}

fn join_frames(spec: AudioSpec) -> u16 {
    u16::try_from(
        u64::from(spec.sample_rate.get())
            .saturating_mul(u64::from(consts::JOIN_MICROS))
            .div_ceil(u64::from(consts::MICROS_PER_SEC)),
    )
    .unwrap_or(u16::MAX)
    .max(consts::MIN_JOIN_FRAMES)
}

fn join_samples(spec: AudioSpec) -> usize {
    usize::from(join_frames(spec)).saturating_mul(usize::from(spec.channels().max(1)))
}

#[cfg(test)]
mod layout_tests {
    use std::num::NonZeroU32;

    use kithara_signal::ChannelLayout;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::pools;

    #[kithara::test]
    #[case::blend(false)]
    #[case::hard_cut(true)]
    fn channel_layout_sync_preserves_prepared_promotion(#[case] hard_cut: bool) {
        let pools = pools();
        let initial = AudioSpec::new(
            ChannelLayout::unspecified(2),
            NonZeroU32::new(22_050).unwrap(),
        );
        let active = AudioSpec::stereo(NonZeroU32::new(44_100).unwrap());
        let incoming = if hard_cut {
            AudioSpec::new(ChannelLayout::MONO, NonZeroU32::new(48_000).unwrap())
        } else {
            active
        };
        let mut blender = GaplessBlender::new(initial, &pools).unwrap();
        blender.prepare_active(incoming).unwrap();
        blender.prepared_outgoing.fill(0.25);
        blender.sync_active(active).unwrap();
        assert_eq!(blender.prepared, incoming);
        assert_eq!(blender.prepared_outgoing.len(), join_samples(incoming));
        assert!(
            blender
                .prepared_outgoing
                .iter()
                .all(|sample| *sample == 0.25)
        );
        assert_eq!(blender.outgoing.len(), join_samples(active));
        if hard_cut {
            blender.replace_active(incoming);
        } else {
            assert!(blender.prepare_join(|tail| tail.iter().all(|sample| *sample == 0.25)));
            blender.commit_join();
        }
        assert_eq!(blender.spec(), incoming);
        assert_eq!(blender.outgoing.len(), join_samples(incoming));
    }
}
