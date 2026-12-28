use std::{collections::VecDeque, num::NonZeroU32};

use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_signal::AudioSpec;
use kithara_stream::{PlayheadState, PlayheadWrite};

use crate::{
    Audio, AudioReadError, AudioSource, ReadChunk, SeekOutcome, SourceDiscontinuity, TrackStep,
};

struct ScriptedChunks<C> {
    playhead: Arc<PlayheadState>,
    spec: AudioSpec,
    steps: VecDeque<TrackStep<C>>,
    revision: u64,
}

/// Replay prepared chunks. Each seek and state change starts the next revision.
#[must_use]
pub fn scripted_chunks<C, I>(cancel: &CancelToken, spec: AudioSpec, steps: I) -> Audio<(), C>
where
    C: ReadChunk,
    I: IntoIterator<Item = TrackStep<C>>,
{
    let playhead = Arc::new(PlayheadState::new());
    let source = ScriptedChunks {
        playhead: Arc::clone(&playhead),
        spec,
        steps: steps.into_iter().collect(),
        revision: 0,
    };
    Audio::with_source(source, spec, playhead, None, cancel)
}

impl<C: ReadChunk> AudioSource for ScriptedChunks<C> {
    type Chunk = C;

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        Some(SourceDiscontinuity::new(self.revision, self.spec))
    }

    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        Some(self.spec.sample_rate)
    }

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.revision += 1;
        self.playhead.set_position(target);
        Ok(SeekOutcome::Landed {
            target,
            landed_at: target,
        })
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        self.spec.sample_rate = rate;
        self.revision += 1;
    }

    fn step_track(&mut self) -> TrackStep<C> {
        let step = self.steps.pop_front().unwrap_or(TrackStep::Eof);
        if matches!(step, TrackStep::StateChanged) {
            self.revision += 1;
        }
        step
    }
}
