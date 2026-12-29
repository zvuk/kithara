use std::num::{NonZeroU32, NonZeroU128};

use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_stream::ReaderSeekSignal;

use super::{
    ComposedDecoder, HeadStrip, PcmOriginState, Prefill,
    state::{PacketBuffer, SeekTrim},
};
use crate::{
    LandingClock, PrepareWait,
    codec::FrameCodec,
    demuxer::{DemuxSeekOutcome, Demuxer},
    error::{DecodeError, DecodeResult},
    traits::DecoderSeekOutcome,
};

/// Per-channel samples dropped from the target packet head so output starts
/// at the seek target, not the packet boundary. Returns 0 when
/// `sample_rate == 0`. Rounds to nearest sample (half-up) so the trim
/// matches `round(target_secs * sample_rate)` callers use to index
/// PCM by absolute sample frame.
pub(super) fn frames_to_trim(frame_pts: Duration, target: Duration, sample_rate: u32) -> u64 {
    if sample_rate == 0 || frame_pts >= target {
        return 0;
    }
    let delta_nanos = target.saturating_sub(frame_pts).as_nanos();
    let sr_u128 = u128::from(sample_rate);
    let frames_u128 = delta_nanos
        .saturating_mul(sr_u128)
        .saturating_add(500_000_000)
        / 1_000_000_000;
    u64::try_from(frames_u128).unwrap_or(u64::MAX)
}

fn frames_to_trim_prefix(
    frame_pts: Duration,
    target: Duration,
    sample_rate: NonZeroU32,
) -> DecodeResult<u64> {
    const NANOS_PER_SECOND: NonZeroU128 = match NonZeroU128::new(1_000_000_000) {
        Some(value) => value,
        None => unreachable!(),
    };
    if frame_pts >= target {
        return Ok(0);
    }
    let spec = AudioSpec::new(ChannelLayout::unspecified(1), sample_rate);
    let first = spec.frame_at(frame_pts)?;
    let basis = AudioChunkInfo {
        spec,
        frame_offset: first,
        frames: 1,
        timestamp: frame_pts,
        ..AudioChunkInfo::default()
    }
    .source_geometry()
    .ok_or(DecodeError::InvalidData {
        detail: "seek prefix PCM geometry overflow",
    })?;
    let target_numerator = target
        .as_nanos()
        .checked_mul(u128::from(sample_rate.get()))
        .ok_or(DecodeError::InvalidData {
            detail: "seek prefix source position overflow",
        })?;
    let (numerator, denominator) = basis
        .output_ratio_at_source(first, (target_numerator, NANOS_PER_SECOND))
        .ok_or(DecodeError::InvalidData {
            detail: "seek prefix inverse geometry overflow",
        })?;
    let position =
        u64::try_from(numerator / denominator).map_err(|_| DecodeError::InvalidData {
            detail: "seek prefix physical position overflow",
        })?;
    Ok(position.saturating_sub(first))
}

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    fn trim_pcm_prefix(
        &mut self,
        frames: &mut u32,
        chunk_pts: &mut Duration,
        intent: SeekTrim,
        target: Duration,
    ) -> DecodeResult<bool> {
        let live_spec = self.codec.spec();
        let trim_frames_u64 = match intent {
            SeekTrim::Nearest(_) => frames_to_trim(*chunk_pts, target, live_spec.sample_rate.get()),
            SeekTrim::Prefix(_) => {
                frames_to_trim_prefix(*chunk_pts, target, live_spec.sample_rate)?
            }
        }
        .min(u64::from(*frames));
        let trim_frames = u32::try_from(trim_frames_u64).unwrap_or(*frames);
        match trim_frames {
            n if n >= *frames => return Ok(true),
            0 => {}
            trim_frames => {
                *frames = frames.saturating_sub(trim_frames);
                let origin = live_spec.frame_at(*chunk_pts)?;
                let position =
                    origin
                        .checked_add(u64::from(trim_frames))
                        .ok_or(DecodeError::InvalidData {
                            detail: "trimmed PCM position overflow",
                        })?;
                let elapsed = live_spec
                    .duration_for(position)?
                    .checked_sub(live_spec.duration_for(origin)?)
                    .ok_or(DecodeError::InvalidData {
                        detail: "trimmed PCM clock moved backward",
                    })?;
                *chunk_pts = chunk_pts
                    .checked_add(elapsed)
                    .ok_or(DecodeError::InvalidData {
                        detail: "trimmed PCM timestamp overflow",
                    })?;
                self.frame_offset = position;
                self.timeline = Some((*chunk_pts, position));
            }
        }

        Ok(false)
    }

    pub(super) fn trim_seek_chunk(
        &mut self,
        frames: &mut u32,
        chunk_pts: &mut Duration,
        frame_end: Duration,
    ) -> DecodeResult<bool> {
        if let Some(intent) = self.pending_seek_target {
            let target = match intent {
                SeekTrim::Nearest(target) | SeekTrim::Prefix(target) => target,
            };
            let decoded_end = chunk_pts.saturating_add(
                self.codec
                    .spec()
                    .duration_for(u64::from(*frames))
                    .unwrap_or(Duration::from_nanos(u64::MAX)),
            );
            if (*frames == 0 && frame_end <= target)
                || (*frames > 0 && matches!(intent, SeekTrim::Nearest(_)) && decoded_end <= target)
            {
                return Ok(true);
            }
            if *frames > 0
                && *chunk_pts < target
                && self.trim_pcm_prefix(frames, chunk_pts, intent, target)?
            {
                return Ok(true);
            }
            if *frames > 0 {
                self.pending_seek_target = None;
            }
        }
        Ok(false)
    }
}

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    fn apply_seek_outcome(&mut self, outcome: DemuxSeekOutcome) -> DecoderSeekOutcome {
        self.past_eof = matches!(outcome, DemuxSeekOutcome::PastEof { .. });
        self.prefill = match outcome {
            DemuxSeekOutcome::Pending(reason) => Prefill::Seeking(reason),
            DemuxSeekOutcome::Landed { .. } | DemuxSeekOutcome::PastEof { .. } => Prefill::Needed,
        };
        let outcome = match outcome {
            DemuxSeekOutcome::Pending(reason) => DecoderSeekOutcome::Pending(reason),
            DemuxSeekOutcome::Landed {
                landed_at,
                landed_byte,
                preroll,
            } => {
                self.frame_offset = self.spec.frame_at(landed_at).unwrap_or(u64::MAX);
                self.timeline = None;
                self.timeline_gap_frames = 0;
                DecoderSeekOutcome::Landed {
                    landed_byte,
                    landed_at,
                    preroll,
                    landed_frame: self.frame_offset,
                    clock: if self.codec.spec().sample_rate.get()
                        == self.demuxer.track_info().sample_rate
                    {
                        self.codec.landing_clock()
                    } else {
                        LandingClock::Restarted
                    },
                }
            }
            DemuxSeekOutcome::PastEof { duration } => {
                self.pending_seek_target = None;
                DecoderSeekOutcome::PastEof { duration }
            }
        };
        self.emit_seek_signal(&outcome);
        outcome
    }

    fn emit_seek_signal(&mut self, outcome: &DecoderSeekOutcome) {
        let signal = match outcome {
            DecoderSeekOutcome::Pending(_) => return,
            DecoderSeekOutcome::Landed {
                landed_byte,
                preroll,
                ..
            } => ReaderSeekSignal::Landed {
                landed_byte: *landed_byte,
                preroll: *preroll,
            },
            DecoderSeekOutcome::PastEof { .. } => ReaderSeekSignal::PastEof,
        };
        if let Some(hooks) = self.hooks.as_mut() {
            hooks.on_seek(signal);
        }
    }

    pub(super) fn prepare_seek(&mut self) -> DecodeResult<Option<DecoderSeekOutcome>> {
        self.prepare_seek_with_wait(PrepareWait::Wait)
    }

    pub(super) fn prepare_seek_with_wait(
        &mut self,
        wait: PrepareWait,
    ) -> DecodeResult<Option<DecoderSeekOutcome>> {
        Ok(self
            .demuxer
            .prepare_seek_with_wait(wait)?
            .map(|outcome| self.apply_seek_outcome(outcome)))
    }

    pub(super) fn seek_selected(
        &mut self,
        pos: Duration,
        prefix: bool,
        wait: PrepareWait,
    ) -> DecodeResult<DecoderSeekOutcome> {
        if !pos.is_zero() && matches!(self.origin, PcmOriginState::Observing(_)) {
            self.origin = PcmOriginState::Sealed;
        }
        let priming = self.codec.priming(self.demuxer.track_info().codec);
        let outcome = self.demuxer.seek_with_wait(pos, priming, wait)?;
        self.codec.flush()?;
        self.head_strip = HeadStrip::default();
        self.zero_frame_count = 0;
        self.pending_seek_target = Some(if prefix {
            SeekTrim::Prefix(pos)
        } else {
            SeekTrim::Nearest(pos)
        });
        if matches!(self.output, Some(Err(_))) {
            self.output = None;
        }
        Ok(self.apply_seek_outcome(outcome))
    }
}
