use std::ops::{Deref, Range};

use kithara_signal::{OutputContext, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};

/// One output block and the borrowed, ordered tempo laws covering its frames.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderContext<'spans> {
    output: OutputContext,
    tempos: &'spans [SessionAnchor],
}

impl<'spans> RenderContext<'spans> {
    /// The pure tempo anchors borrowed by this slice.
    #[must_use]
    pub const fn tempos(&self) -> &'spans [SessionAnchor] {
        self.tempos
    }

    /// Borrows pure tempo spans. An empty slice supplies physical time only.
    #[must_use]
    pub fn new(output: OutputContext, tempos: &'spans [SessionAnchor]) -> Option<Self> {
        if tempos
            .first()
            .is_some_and(|anchor| anchor.frame() > output.output_frames().start)
            || tempos
                .iter()
                .any(|anchor| anchor.sample_rate() != output.sample_rate())
            || tempos
                .windows(2)
                .any(|pair| pair[0].frame() >= pair[1].frame())
        {
            return None;
        }
        Some(Self { output, tempos })
    }

    /// Slices output and tempo spans together, retaining the law active at the start.
    #[must_use]
    pub fn for_output_range(&self, range: Range<usize>) -> Option<Self> {
        let output = self.output.for_output_range(range)?;
        let first = self
            .tempos
            .partition_point(|anchor| anchor.frame() <= output.output_frames().start)
            .saturating_sub(1);
        let end = self
            .tempos
            .partition_point(|anchor| anchor.frame() < output.output_frames().end);
        Self::new(
            output,
            &self.tempos[first..end.max((first + 1).min(self.tempos.len()))],
        )
    }

    /// The accepted law active on `frame`, never a later span's extrapolation.
    #[must_use]
    pub fn anchor_at(&self, frame: SessionFrame) -> Option<SessionAnchor> {
        if frame < self.output.output_frames().start || frame > self.output.output_frames().end {
            return None;
        }
        let index = self
            .tempos
            .partition_point(|anchor| anchor.frame() <= frame)
            .checked_sub(1)?;
        self.tempos.get(index).copied()
    }

    /// The continuous session beat on this block's accepted law.
    #[must_use]
    pub fn beat_at(&self, frame: SessionFrame) -> Option<SessionBeat> {
        self.anchor_at(frame)?.beat_at(frame).ok()
    }

    /// The next tempo boundary strictly after `frame` inside this block.
    #[must_use]
    pub fn next_tempo(&self, frame: SessionFrame) -> Option<SessionFrame> {
        self.tempos
            .iter()
            .find(|anchor| anchor.frame() > frame)
            .map(SessionAnchor::frame)
    }
}

impl Deref for RenderContext<'_> {
    type Target = OutputContext;

    fn deref(&self) -> &Self::Target {
        &self.output
    }
}
