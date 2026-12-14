use std::io::{Error, ErrorKind};

use kithara_stream::{MediaInfo, OpenedReader, PendingReason, ReaderControl, VariantControl};

use super::{
    DelayHead, DelayLevel, DelayReason, DiscoveryFailure, EncoderDelay, EncoderDelays, measure,
};
use crate::{DecodeError, DecodeResult, Decoder, DecoderChunkOutcome, consts};

struct Anchor {
    index: usize,
    info: MediaInfo,
    delay: EncoderDelay,
}

impl Anchor {
    fn compare<F>(
        self,
        info: &MediaInfo,
        source: &dyn VariantControl,
        control: &ReaderControl,
        open: &mut F,
    ) -> DecodeResult<Result<EncoderDelay, DelayReason>>
    where
        F: FnMut(OpenedReader, &MediaInfo) -> DecodeResult<Box<dyn Decoder>>,
    {
        let anchor_head = match self.read_head(source, control, open)? {
            Ok(head) => head,
            Err(reason) => return Ok(Err(reason)),
        };
        let index = self.index;
        let anchor_delay = self.delay;
        let variant = info.variant_index.ok_or(DecodeError::InvalidData {
            detail: "comparison variant index is missing",
        })? as usize;
        let Some(mut head_decoder) = open_head(info, source, control, open)? else {
            return Ok(Err(DelayReason::DiscoveryIncomplete {
                variant,
                cause: DiscoveryFailure::ReaderUnavailable,
            }));
        };
        let playing_head = acquire_head(&mut *head_decoder, control)?;
        let initial = head_decoder
            .encoder_delay()
            .ok_or(DecodeError::InvalidData {
                detail: "comparison delay is unavailable",
            })?;
        if matches!(initial.level, DelayLevel::Declared | DelayLevel::Lossless) {
            return Ok(Ok(initial));
        }
        let profile = head_decoder
            .delay_profile()
            .ok_or(DecodeError::InvalidData {
                detail: "decoded comparison profile is unavailable",
            })?;
        let anchor_frames = kithara_signal::rescale_frame_round(
            anchor_delay.frames,
            anchor_delay.sample_rate,
            anchor_head.sample_rate,
        )
        .ok_or(DecodeError::InvalidData {
            detail: "anchor delay overflow",
        })?;
        let table_frames = profile.table_frames().ok_or(DecodeError::InvalidData {
            detail: "decoded comparison profile has no fixed delay estimate",
        })?;
        let bound = kithara_signal::rescale_frame_round(
            table_frames,
            profile.sample_rate,
            playing_head.sample_rate,
        )
        .ok_or(DecodeError::InvalidData {
            detail: "profile delay bound overflow",
        })?;
        Ok(Ok(
            match measure(&playing_head, &anchor_head, anchor_frames, bound) {
                Ok(frames) => EncoderDelay {
                    frames,
                    sample_rate: playing_head.sample_rate,
                    level: DelayLevel::Measured { anchor: index },
                },
                Err(reason) => EncoderDelay {
                    frames: table_frames,
                    sample_rate: profile.sample_rate,
                    level: DelayLevel::Profile { reason },
                },
            },
        ))
    }

    fn read_head<F>(
        &self,
        source: &dyn VariantControl,
        control: &ReaderControl,
        open: &mut F,
    ) -> DecodeResult<Result<DelayHead, DelayReason>>
    where
        F: FnMut(OpenedReader, &MediaInfo) -> DecodeResult<Box<dyn Decoder>>,
    {
        let mut anchor = match open_head(&self.info, source, control, open) {
            Ok(Some(decoder)) => decoder,
            result => {
                check_cancel(control)?;
                return Ok(Err(DelayReason::DiscoveryIncomplete {
                    variant: self.index,
                    cause: if result.is_err() {
                        DiscoveryFailure::OpenFailed
                    } else {
                        DiscoveryFailure::ReaderUnavailable
                    },
                }));
            }
        };
        let Ok(head) = acquire_head(&mut *anchor, control) else {
            check_cancel(control)?;
            return Ok(Err(DelayReason::DiscoveryIncomplete {
                variant: self.index,
                cause: DiscoveryFailure::HeadFailed,
            }));
        };
        anchor.release_input();
        drop(anchor);
        check_cancel(control)?;
        Ok(Ok(head))
    }
}

impl EncoderDelays {
    fn apply(
        &self,
        playing: &mut dyn Decoder,
        variant: usize,
        delay: EncoderDelay,
    ) -> DecodeResult<()> {
        playing.set_encoder_delay(self.settle(variant, delay))
    }

    fn discover_anchor<F>(
        &self,
        mut candidates: Vec<MediaInfo>,
        variant: usize,
        source: &dyn VariantControl,
        control: &ReaderControl,
        open: &mut F,
    ) -> DecodeResult<Result<Anchor, DelayReason>>
    where
        F: FnMut(OpenedReader, &MediaInfo) -> DecodeResult<Box<dyn Decoder>>,
    {
        candidates.sort_by_key(|info| {
            let index = info
                .variant_index
                .map_or(usize::MAX, |index| index as usize);
            let cached = self.get(index);
            let lossless = cached.is_some_and(|delay| matches!(delay.level, DelayLevel::Lossless))
                || info.codec.is_some_and(|codec| {
                    matches!(
                        codec,
                        kithara_stream::AudioCodec::Flac
                            | kithara_stream::AudioCodec::Alac
                            | kithara_stream::AudioCodec::Pcm
                            | kithara_stream::AudioCodec::Ape
                    )
                });
            let declared = cached.is_some_and(|delay| matches!(delay.level, DelayLevel::Declared));
            (
                if lossless {
                    0
                } else if declared {
                    1
                } else {
                    2
                },
                index,
            )
        });
        let mut incomplete = None;
        for info in candidates {
            let Some(index) = info.variant_index.map(|index| index as usize) else {
                incomplete.get_or_insert(DelayReason::DiscoveryIncomplete {
                    variant,
                    cause: DiscoveryFailure::MetadataUnavailable,
                });
                continue;
            };
            if index == variant {
                continue;
            }
            if let Some(reason) = self.pending_profile(index) {
                if matches!(reason, DelayReason::DiscoveryIncomplete { variant, .. } if variant == index)
                {
                    incomplete.get_or_insert(reason);
                }
                continue;
            }
            if let Some(settled) = self.get(index) {
                match settled.level {
                    DelayLevel::Profile { reason } => {
                        if matches!(reason, DelayReason::DiscoveryIncomplete { variant, .. } if variant == index)
                        {
                            incomplete.get_or_insert(reason);
                        }
                        continue;
                    }
                    DelayLevel::Measured { .. } => continue,
                    DelayLevel::Declared | DelayLevel::Lossless => {
                        return Ok(Ok(Anchor {
                            index,
                            info,
                            delay: settled,
                        }));
                    }
                }
            }
            check_cancel(control)?;
            let reader = match source.open_inactive_reader(index, control.cancel_token(), None) {
                Ok(Some(reader)) => reader,
                result => {
                    check_cancel(control)?;
                    let cause = if result.is_err() {
                        DiscoveryFailure::OpenFailed
                    } else {
                        DiscoveryFailure::ReaderUnavailable
                    };
                    incomplete.get_or_insert(DelayReason::DiscoveryIncomplete {
                        variant: index,
                        cause,
                    });
                    continue;
                }
            };
            let Ok(anchor) = open(reader, &info) else {
                check_cancel(control)?;
                incomplete.get_or_insert(DelayReason::DiscoveryIncomplete {
                    variant: index,
                    cause: DiscoveryFailure::OpenFailed,
                });
                continue;
            };
            let Some(delay) = self.get(index).or_else(|| anchor.encoder_delay()) else {
                incomplete.get_or_insert(DelayReason::DiscoveryIncomplete {
                    variant: index,
                    cause: DiscoveryFailure::MetadataUnavailable,
                });
                continue;
            };
            let anchor_delay = match delay.level {
                DelayLevel::Declared | DelayLevel::Lossless => delay,
                DelayLevel::Profile { reason } => {
                    if matches!(reason, DelayReason::DiscoveryIncomplete { variant, .. } if variant == index)
                    {
                        incomplete.get_or_insert(reason);
                    }
                    continue;
                }
                DelayLevel::Measured { .. } => continue,
            };
            drop(anchor);
            return Ok(Ok(Anchor {
                index,
                info,
                delay: anchor_delay,
            }));
        }
        Ok(Err(incomplete.unwrap_or(DelayReason::NoAnchor)))
    }

    /// Resolve a playing decoder once, using independent source inputs.
    /// Cached and metadata-final decisions need no PCM preparation.
    /// A table decision waits for successfully prepared PCM before settling.
    /// Candidate metadata is inspected sequentially; only a verified anchor and
    /// the playing variant are decoded for comparison.
    ///
    /// # Errors
    /// Propagates track cancellation and playing input failures.
    pub fn resolve<F>(
        &self,
        playing: &mut dyn Decoder,
        variant: usize,
        source: Option<&dyn VariantControl>,
        control: &ReaderControl,
        mut open: F,
    ) -> DecodeResult<()>
    where
        F: FnMut(OpenedReader, &MediaInfo) -> DecodeResult<Box<dyn Decoder>>,
    {
        check_cancel(control)?;
        if let Some(settled) = self.get(variant) {
            return playing.set_encoder_delay(settled);
        }
        let Some(initial) = playing.encoder_delay() else {
            return Ok(());
        };
        if matches!(initial.level, DelayLevel::Declared | DelayLevel::Lossless) {
            return self.apply(playing, variant, initial);
        }
        if self.pending_profile(variant).is_some() {
            return Ok(());
        }
        let Some(source) = source else {
            return self.use_profile(playing, variant, DelayReason::NoAnchor);
        };
        let Some(candidates) = source.delay_candidates() else {
            return self.use_profile(
                playing,
                variant,
                DelayReason::DiscoveryIncomplete {
                    variant,
                    cause: DiscoveryFailure::MetadataUnavailable,
                },
            );
        };
        let Some(info) = candidates
            .iter()
            .find(|info| info.variant_index.map(|index| index as usize) == Some(variant))
            .cloned()
        else {
            return self.use_profile(
                playing,
                variant,
                DelayReason::DiscoveryIncomplete {
                    variant,
                    cause: DiscoveryFailure::MetadataUnavailable,
                },
            );
        };
        let selected = self.discover_anchor(candidates, variant, source, control, &mut open)?;
        check_cancel(control)?;
        let anchor = match selected {
            Ok(anchor) => anchor,
            Err(reason) => return self.use_profile(playing, variant, reason),
        };
        let compared = anchor.compare(&info, source, control, &mut open)?;
        check_cancel(control)?;
        match compared {
            Ok(delay) => self.apply(playing, variant, delay),
            Err(reason) => self.use_profile(playing, variant, reason),
        }
    }

    fn use_profile(
        &self,
        playing: &mut dyn Decoder,
        variant: usize,
        reason: DelayReason,
    ) -> DecodeResult<()> {
        if let Some(settled) = self.defer_profile(variant, reason) {
            playing.set_encoder_delay(settled)
        } else {
            self.settle_prepared(playing, variant).map(|_| ())
        }
    }
}

fn open_head<F>(
    info: &MediaInfo,
    source: &dyn VariantControl,
    control: &ReaderControl,
    open: &mut F,
) -> DecodeResult<Option<Box<dyn Decoder>>>
where
    F: FnMut(OpenedReader, &MediaInfo) -> DecodeResult<Box<dyn Decoder>>,
{
    let index = info.variant_index.ok_or(DecodeError::InvalidData {
        detail: "head variant index is missing",
    })? as usize;
    source
        .open_inactive_reader(
            index,
            control.cancel_token(),
            Some(consts::ENCODER_DELAY_HEAD_DURATION),
        )
        .map_err(|error| DecodeError::Io {
            source: Error::other(error),
        })?
        .map(|reader| open(reader, info))
        .transpose()
}

fn check_cancel(control: &ReaderControl) -> DecodeResult<()> {
    if control.cancel_token().is_cancelled() {
        return Err(DecodeError::Io {
            source: Error::new(
                ErrorKind::Interrupted,
                "encoder delay preparation cancelled",
            ),
        });
    }
    Ok(())
}

fn acquire_head(decoder: &mut dyn Decoder, control: &ReaderControl) -> DecodeResult<DelayHead> {
    let mut head = DelayHead {
        samples: Vec::new(),
        sample_rate: decoder.spec().sample_rate,
        rebase_frames: 0,
    };
    loop {
        check_cancel(control)?;
        match decoder.next_chunk()? {
            DecoderChunkOutcome::Chunk(chunk) => {
                if head.samples.is_empty() {
                    head.sample_rate = chunk.meta.spec.sample_rate;
                    let profile = decoder.delay_profile().ok_or(DecodeError::InvalidData {
                        detail: "head PCM profile is unavailable",
                    })?;
                    head.rebase_frames = kithara_signal::rescale_frame_round(
                        profile.rebase_frames,
                        profile.sample_rate,
                        head.sample_rate,
                    )
                    .ok_or(DecodeError::InvalidData {
                        detail: "head PCM strip overflows",
                    })?;
                } else if head.sample_rate != chunk.meta.spec.sample_rate {
                    return Err(DecodeError::InvalidData {
                        detail: "head PCM rate changed",
                    });
                }
                let frames = usize::try_from(
                    chunk
                        .meta
                        .spec
                        .frame_at(consts::ENCODER_DELAY_HEAD_DURATION)?,
                )?;
                let channels = usize::from(chunk.meta.spec.channels());
                if channels == 0 {
                    return Err(DecodeError::InvalidData {
                        detail: "head PCM has no channels",
                    });
                }
                let pending = frames.saturating_sub(head.samples.len());
                let width = f32::from(chunk.meta.spec.channels());
                head.samples.extend(
                    chunk
                        .samples
                        .chunks_exact(channels)
                        .take(pending)
                        .map(|frame| frame.iter().sum::<f32>() / width),
                );
                if head.samples.len() >= frames {
                    return Ok(head);
                }
            }
            DecoderChunkOutcome::Eof => return Ok(head),
            DecoderChunkOutcome::Advanced | DecoderChunkOutcome::Pending(PendingReason::Retry) => {}
            DecoderChunkOutcome::Pending(_) => {
                return Err(DecodeError::InvalidData {
                    detail: "inactive head preparation incomplete",
                });
            }
        }
    }
}
