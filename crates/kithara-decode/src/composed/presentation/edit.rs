use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;

use crate::{codec::FrameCodec, composed::ComposedDecoder, demuxer::Demuxer};

impl<D, C, S, B> ComposedDecoder<D, C, S, B>
where
    D: Demuxer,
    B: crate::composed::state::PacketBuffer,
    C: FrameCodec<B>,
    S: HasPool<B::Key>,
{
    pub(in crate::composed) fn edit_projection(&self) -> Option<(Duration, Duration)> {
        if let Some((edit, media)) = self.resolved_edit() {
            let native = self.demuxer.media_origin()?;
            let previous = match self
                .demuxer
                .track_info()
                .gapless
                .filter(|_| !native.is_zero())
            {
                Some(declared) => crate::mp4::TrackEdit::Offset {
                    media_time: declared.info.leading_frames,
                    segment: None,
                }
                .media_origin(crate::mp4::Mp4MediaTiming {
                    timescale: declared.rate.get(),
                    duration: 0,
                })?,
                None => Duration::ZERO,
            };
            return Some((previous, edit.media_origin(media)?));
        }
        if self.demuxer.media_origin() == Some(Duration::ZERO)
            && let Some(info) = self.codec.track_info().gapless
        {
            let edit = crate::mp4::TrackEdit::Offset {
                media_time: info.leading_frames,
                segment: None,
            };
            let media = crate::mp4::Mp4MediaTiming {
                timescale: self.spec.sample_rate.get(),
                duration: 0,
            };
            return Some((Duration::ZERO, edit.media_origin(media)?));
        }
        Some((Duration::ZERO, Duration::ZERO))
    }

    pub(in crate::composed) fn resolved_edit(
        &self,
    ) -> Option<(crate::mp4::TrackEdit, crate::mp4::Mp4MediaTiming)> {
        if self.encoder_delay.is_none() && self.demuxer.track_info().gapless.is_none() {
            return None;
        }
        let delay = self.resolved_delay()?;
        let profile = self.codec_delay_profile()?;
        let rebase = kithara_signal::rescale_frame_round(
            profile.rebase_frames,
            profile.sample_rate,
            delay.sample_rate,
        )?;
        Some((
            crate::mp4::TrackEdit::Offset {
                media_time: delay.frames.checked_sub(rebase)?,
                segment: None,
            },
            crate::mp4::Mp4MediaTiming {
                timescale: delay.sample_rate.get(),
                duration: 0,
            },
        ))
    }

    pub(in crate::composed) fn source_media_origin(&self) -> Option<Duration> {
        let native = self.demuxer.media_origin()?;
        if let Some((edit, media)) = self.resolved_edit() {
            return edit.media_origin(media);
        }
        let (previous, resolved) = self.edit_projection()?;
        native
            .checked_add(resolved)?
            .checked_sub(previous)?
            .checked_sub(self.codec.media_time_rebase()?)
    }
}
