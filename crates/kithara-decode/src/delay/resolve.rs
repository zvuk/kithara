use std::io;

use kithara_stream::{MediaInfo, OpenedReader, ReaderControl, VariantControl};

use super::{
    DelayHead, DelayLevel, DelayProfile, DelayReason, DiscoveryFailure, EncoderDelay,
    EncoderDelays, measure,
};
use crate::{DecodeError, DecodeResult, Decoder, DecoderChunkOutcome};

struct Anchor {
    index: usize,
    decoder: Box<dyn Decoder>,
    delay: EncoderDelay,
}

impl Anchor {
    fn compare<F>(
        self,
        variant: usize,
        initial: EncoderDelay,
        profile: DelayProfile,
        source: &dyn VariantControl,
        control: &ReaderControl,
        open: &mut F,
    ) -> DecodeResult<EncoderDelay>
    where
        F: FnMut(OpenedReader) -> DecodeResult<Box<dyn Decoder>>,
    {
        let Self {
            index,
            decoder: mut anchor,
            delay: anchor_delay,
        } = self;
        let Ok(anchor_head) = acquire_head(&mut *anchor, control) else {
            check_cancel(control)?;
            return Ok(EncoderDelay {
                level: DelayLevel::Profile {
                    reason: DelayReason::DiscoveryIncomplete {
                        variant: index,
                        cause: DiscoveryFailure::HeadFailed,
                    },
                },
                ..initial
            });
        };
        anchor.release_input();
        drop(anchor);
        check_cancel(control)?;
        let Some(reader) =
            source
                .open_inactive_reader(variant)
                .map_err(|error| DecodeError::Io {
                    source: io::Error::other(error),
                })?
        else {
            return Ok(EncoderDelay {
                level: DelayLevel::Profile {
                    reason: DelayReason::DiscoveryIncomplete {
                        variant,
                        cause: DiscoveryFailure::ReaderUnavailable,
                    },
                },
                ..initial
            });
        };
        let mut head_decoder = open(reader)?;
        let playing_head = acquire_head(&mut *head_decoder, control)?;
        let anchor_frames = kithara_signal::rescale_frame_round(
            anchor_delay.frames,
            anchor_delay.sample_rate,
            anchor_head.sample_rate,
        )
        .ok_or(DecodeError::InvalidData {
            detail: "anchor delay overflow",
        })?;
        let bound = kithara_signal::rescale_frame_round(
            profile.table_frames(),
            profile.sample_rate,
            playing_head.sample_rate,
        )
        .ok_or(DecodeError::InvalidData {
            detail: "profile delay bound overflow",
        })?;
        let measured = measure(&playing_head, &anchor_head, anchor_frames, bound);
        Ok(match measured {
            Ok(frames) => EncoderDelay {
                frames,
                sample_rate: playing_head.sample_rate,
                level: DelayLevel::Measured { anchor: index },
            },
            Err(reason) => EncoderDelay {
                level: DelayLevel::Profile { reason },
                ..initial
            },
        })
    }
}

impl EncoderDelays {
    /// Resolve a playing decoder once, using independent source inputs.
    /// Cached and metadata-final decisions need no PCM preparation.
    /// Candidate metadata is inspected sequentially; only a verified anchor and
    /// the playing variant are decoded for comparison.
    ///
    /// # Errors
    /// Propagates track cancellation and playing input failures.
    pub fn resolve<F>(
        &mut self,
        playing: &mut dyn Decoder,
        variant: usize,
        source: Option<&dyn VariantControl>,
        control: &ReaderControl,
        mut open: F,
    ) -> DecodeResult<()>
    where
        F: FnMut(OpenedReader) -> DecodeResult<Box<dyn Decoder>>,
    {
        check_cancel(control)?;
        if let Some(settled) = self.get(variant) {
            return playing.set_encoder_delay(settled);
        }
        let Some(mut initial) = playing.encoder_delay() else {
            return Ok(());
        };
        if !matches!(initial.level, DelayLevel::Declared | DelayLevel::Lossless) {
            playing.prepare_encoder_delay()?;
            check_cancel(control)?;
            initial = playing.encoder_delay().ok_or(DecodeError::InvalidData {
                detail: "encoder delay disappeared after PCM preparation",
            })?;
        }
        if matches!(initial.level, DelayLevel::Declared | DelayLevel::Lossless) {
            self.settle(variant, initial);
            return Ok(());
        }
        let Some(profile) = playing.delay_profile() else {
            return Ok(());
        };
        let Some(source) = source else {
            return self.apply(playing, variant, initial);
        };
        let Some(candidates) = source.delay_candidates() else {
            return self.use_profile(
                playing,
                variant,
                initial,
                DelayReason::DiscoveryIncomplete {
                    variant,
                    cause: DiscoveryFailure::MetadataUnavailable,
                },
            );
        };
        let selected = self.discover_anchor(candidates, variant, source, control, &mut open)?;
        let anchor = match selected {
            Ok(anchor) => anchor,
            Err(reason) => return self.use_profile(playing, variant, initial, reason),
        };
        let delay = anchor.compare(variant, initial, profile, source, control, &mut open)?;
        check_cancel(control)?;
        self.apply(playing, variant, delay)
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
        F: FnMut(OpenedReader) -> DecodeResult<Box<dyn Decoder>>,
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
                incomplete = Some(DelayReason::DiscoveryIncomplete {
                    variant,
                    cause: DiscoveryFailure::MetadataUnavailable,
                });
                continue;
            };
            if index == variant {
                continue;
            }
            check_cancel(control)?;
            let reader = match source.open_inactive_reader(index) {
                Ok(Some(reader)) => reader,
                result => {
                    check_cancel(control)?;
                    let cause = if result.is_err() {
                        DiscoveryFailure::OpenFailed
                    } else {
                        DiscoveryFailure::ReaderUnavailable
                    };
                    incomplete = Some(DelayReason::DiscoveryIncomplete {
                        variant: index,
                        cause,
                    });
                    continue;
                }
            };
            let Ok(anchor) = open(reader) else {
                check_cancel(control)?;
                incomplete = Some(DelayReason::DiscoveryIncomplete {
                    variant: index,
                    cause: DiscoveryFailure::OpenFailed,
                });
                continue;
            };
            let verified = |delay: &EncoderDelay| {
                matches!(delay.level, DelayLevel::Declared | DelayLevel::Lossless)
            };
            let Some(anchor_delay) = self
                .get(index)
                .filter(verified)
                .or_else(|| anchor.encoder_delay().filter(verified))
            else {
                incomplete = Some(DelayReason::DiscoveryIncomplete {
                    variant: index,
                    cause: DiscoveryFailure::MetadataUnavailable,
                });
                continue;
            };
            return Ok(Ok(Anchor {
                index,
                decoder: anchor,
                delay: anchor_delay,
            }));
        }
        Ok(Err(incomplete.unwrap_or(DelayReason::NoAnchor)))
    }

    fn use_profile(
        &mut self,
        playing: &mut dyn Decoder,
        variant: usize,
        initial: EncoderDelay,
        reason: DelayReason,
    ) -> DecodeResult<()> {
        self.apply(
            playing,
            variant,
            EncoderDelay {
                level: DelayLevel::Profile { reason },
                ..initial
            },
        )
    }

    fn apply(
        &mut self,
        playing: &mut dyn Decoder,
        variant: usize,
        delay: EncoderDelay,
    ) -> DecodeResult<()> {
        let delay = self.get(variant).unwrap_or(delay);
        playing.set_encoder_delay(delay)?;
        self.settle(variant, delay);
        Ok(())
    }
}

fn check_cancel(control: &ReaderControl) -> DecodeResult<()> {
    if control.cancel_token().is_cancelled() {
        return Err(DecodeError::Io {
            source: io::Error::new(
                io::ErrorKind::Interrupted,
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
    };
    loop {
        check_cancel(control)?;
        match decoder.next_chunk()? {
            DecoderChunkOutcome::Chunk(chunk) => {
                if head.samples.is_empty() {
                    head.sample_rate = chunk.meta.spec.sample_rate;
                } else if head.sample_rate != chunk.meta.spec.sample_rate {
                    return Err(DecodeError::InvalidData {
                        detail: "head PCM rate changed",
                    });
                }
                let frames = usize::try_from(head.sample_rate.get())?
                    .checked_mul(3)
                    .ok_or(DecodeError::InvalidData {
                        detail: "head frame count overflow",
                    })?;
                let channels = usize::from(chunk.meta.spec.channels);
                if channels == 0 {
                    return Err(DecodeError::InvalidData {
                        detail: "head PCM has no channels",
                    });
                }
                for frame in chunk
                    .samples
                    .chunks_exact(channels)
                    .take(frames.saturating_sub(head.samples.len()))
                {
                    head.samples
                        .push(frame.iter().sum::<f32>() / f32::from(chunk.meta.spec.channels));
                }
                if head.samples.len() >= frames {
                    return Ok(head);
                }
            }
            DecoderChunkOutcome::Eof => return Ok(head),
            DecoderChunkOutcome::Pending(kithara_stream::PendingReason::Retry) => {}
            DecoderChunkOutcome::Pending(_) => {
                return Err(DecodeError::InvalidData {
                    detail: "inactive head preparation incomplete",
                });
            }
        }
    }
}
