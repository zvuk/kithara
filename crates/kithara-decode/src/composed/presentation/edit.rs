use kithara_bufpool::HasPool;
use kithara_platform::time::Duration;

use crate::{codec::FrameCodec, composed::ComposedDecoder, delay::DelayLevel, demuxer::Demuxer};

impl<D, C, S> ComposedDecoder<D, C, S>
where
    D: Demuxer,
    C: FrameCodec,
    S: HasPool<f32>,
{
    pub(in crate::composed) fn synthetic_edit(
        &self,
    ) -> Option<(crate::mp4::TrackEdit, crate::mp4::Mp4MediaTiming)> {
        let delay = self.encoder_delay?;
        if matches!(delay.level, DelayLevel::Declared) {
            return None;
        }
        Some((
            crate::mp4::TrackEdit::Offset {
                media_time: delay.frames,
                segment: None,
            },
            crate::mp4::Mp4MediaTiming {
                timescale: delay.sample_rate.get(),
                duration: 0,
            },
        ))
    }

    pub(in crate::composed) fn edit_projection(&self) -> Option<(Duration, Duration)> {
        if let Some((edit, media)) = self.synthetic_edit() {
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

    pub(in crate::composed) fn source_media_origin(&self) -> Option<Duration> {
        let native = self.demuxer.media_origin()?;
        let (previous, resolved) = self.edit_projection()?;
        native
            .checked_add(resolved)?
            .checked_sub(previous)?
            .checked_sub(self.codec.media_time_rebase()?)
    }
}
