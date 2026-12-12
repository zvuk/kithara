use std::{collections::VecDeque, num::NonZeroU32};

use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;

use crate::{
    DecodeError, DecodeResult,
    demuxer::{Frame, PacketMetadata},
};

struct Interval {
    pts: Duration,
    valid: u64,
    block: u64,
    consumed: u64,
    metadata: PacketMetadata,
}

pub(super) enum Output {
    Samples {
        frames: u64,
        metadata: PacketMetadata,
    },
    Padding(u64),
}

#[derive(Default)]
pub(super) struct Timing {
    intervals: VecDeque<Interval>,
    decoded_at: Option<Duration>,
    rate: Option<NonZeroU32>,
}

impl Timing {
    pub(super) fn clear(&mut self) {
        self.intervals.clear();
        self.decoded_at = None;
        self.rate = None;
    }

    pub(super) fn decoded_pts(&self) -> Option<Duration> {
        self.decoded_at
            .or_else(|| self.intervals.front().map(|interval| interval.pts))
    }

    pub(super) fn is_complete(&self) -> bool {
        self.intervals.is_empty()
    }

    pub(super) fn push(
        &mut self,
        frame: Frame<'_>,
        metadata: PacketMetadata,
        spec: AudioSpec,
        block: u64,
    ) -> DecodeResult<()> {
        if self
            .rate
            .is_some_and(|previous| previous != spec.sample_rate)
            && !self.intervals.is_empty()
        {
            return Err(DecodeError::InvalidData {
                detail: "AAC output rate changed with pending packet intervals",
            });
        }
        self.rate = Some(spec.sample_rate);
        let valid = if frame.duration.is_zero() {
            block
        } else {
            spec.frame_at(frame.duration)?
        };
        if valid > block || block == 0 {
            return Err(DecodeError::InvalidData {
                detail: "AAC presentation exceeds its decoded block",
            });
        }
        self.intervals
            .try_reserve(1)
            .map_err(DecodeError::backend)?;
        self.intervals.push_back(Interval {
            pts: frame.pts,
            valid,
            block,
            consumed: 0,
            metadata,
        });
        Ok(())
    }

    pub(super) fn take(&mut self, available: u64, spec: AudioSpec) -> DecodeResult<Output> {
        let interval = self.intervals.front_mut().ok_or(DecodeError::InvalidData {
            detail: "AAC decoder emitted PCM beyond its supplied packets",
        })?;
        let step = if interval.consumed < interval.valid {
            let frames = available.min(interval.valid - interval.consumed);
            let start = spec.frame_at(interval.pts)?;
            let end = start
                .checked_add(interval.consumed)
                .ok_or(DecodeError::InvalidData {
                    detail: "AAC PCM frame position overflow",
                })?;
            let elapsed = spec
                .duration_for(end)?
                .checked_sub(spec.duration_for(start)?)
                .ok_or(DecodeError::InvalidData {
                    detail: "AAC PCM frame phase underflow",
                })?;
            let at = interval
                .pts
                .checked_add(elapsed)
                .ok_or(DecodeError::InvalidData {
                    detail: "AAC PCM position overflow",
                })?;
            let metadata = PacketMetadata {
                source_bytes: if interval.consumed == 0 {
                    interval.metadata.source_bytes
                } else {
                    0
                },
                ..interval.metadata
            };
            interval.consumed += frames;
            self.decoded_at = Some(at);
            Output::Samples { frames, metadata }
        } else {
            let frames = available.min(interval.block - interval.consumed);
            interval.consumed += frames;
            Output::Padding(frames)
        };
        if interval.consumed == interval.block {
            self.intervals.pop_front();
        }
        Ok(step)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_signal::{ChannelLayout, Speakers};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn channel_layout_timing_retains_pending_packet_clocks_across_role_changes() {
        let rate = NonZeroU32::new(48_000).unwrap();
        let unknown = AudioSpec::new(ChannelLayout::unspecified(2), rate);
        let positioned = AudioSpec::new(
            ChannelLayout::try_from(Speakers::SIDE_LEFT | Speakers::SIDE_RIGHT).unwrap(),
            rate,
        );
        let step = unknown.duration_for(1).unwrap();
        let mut timing = Timing::default();
        for (spec, pts) in [(unknown, Duration::ZERO), (positioned, step)] {
            timing
                .push(
                    Frame {
                        data: &[],
                        packet_desc: &[],
                        duration: step,
                        pts,
                    },
                    PacketMetadata::default(),
                    spec,
                    1,
                )
                .unwrap();
        }
        assert!(matches!(
            timing.take(1, positioned).unwrap(),
            Output::Samples { frames: 1, .. }
        ));
        assert_eq!(timing.decoded_pts(), Some(Duration::ZERO));
        assert!(matches!(
            timing.take(1, positioned).unwrap(),
            Output::Samples { frames: 1, .. }
        ));
        assert_eq!(timing.decoded_pts(), Some(step));
        assert!(timing.is_complete());
    }
}
