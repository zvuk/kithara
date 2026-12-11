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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
    use kithara_sync::{SessionAnchor, SessionBeat};
    use kithara_test_utils::kithara;

    use super::RenderContext;

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(48_000).expect("rate")
    }

    fn output(end: i64) -> OutputContext {
        OutputContext::new(
            SessionFrame::new(0)..SessionFrame::new(end),
            rate(),
            SessionEpoch::new(0),
            None,
        )
        .expect("range")
    }

    #[kithara::test]
    fn borrowed_tempo_spans_slice_across_a_boundary_without_host_types() {
        let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate())
            .expect("anchor");
        let second = first
            .retarget_tempo(SessionFrame::new(117), 1.0)
            .expect("step");
        let anchors = [first, second];
        let context = RenderContext::new(output(512), &anchors).expect("spans");
        let across = context.for_output_range(64..256).expect("across");
        assert_eq!(across.tempos(), &anchors);
        assert_eq!(across.anchor_at(SessionFrame::new(116)), Some(first));
        assert_eq!(across.anchor_at(SessionFrame::new(117)), Some(second));
        assert_eq!(
            across.next_tempo(SessionFrame::new(64)),
            Some(SessionFrame::new(117))
        );
        let head = context.for_output_range(0..117).expect("head");
        assert_eq!(head.tempos(), &[first]);
        let tail = context.for_output_range(117..512).expect("tail");
        assert_eq!(tail.tempos(), &[second]);
        assert_eq!(
            tail.beat_at(SessionFrame::new(200)),
            context.beat_at(SessionFrame::new(200))
        );
    }

    #[kithara::test]
    fn partitions_agree_on_beat_progress_across_a_tempo_step() {
        let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate())
            .expect("anchor");
        let second = first
            .retarget_tempo(SessionFrame::new(117), 1.0)
            .expect("step");
        let anchors = [first, second];
        let context = RenderContext::new(output(384), &anchors).expect("spans");
        let mut reference = Vec::new();
        for frame in 0..384 {
            reference.push(f64::from(
                context
                    .beat_at(SessionFrame::new(frame))
                    .expect("reference beat"),
            ));
        }
        for block in [48_usize, 117, 200] {
            let mut at = 0_usize;
            while at < 384 {
                let end = (at + block).min(384);
                let slice = context.for_output_range(at..end).expect("partition");
                for (offset, frame) in (at..end).enumerate() {
                    let beat = f64::from(
                        slice
                            .beat_at(SessionFrame::new(i64::try_from(frame).expect("frame")))
                            .expect("beat"),
                    );
                    assert_eq!(beat, reference[at + offset]);
                }
                at = end;
            }
        }
    }
}
