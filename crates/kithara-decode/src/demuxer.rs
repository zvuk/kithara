use std::task::Poll;

use kithara_platform::time::Duration;
pub(crate) use kithara_stream::PrerollHint;
use kithara_stream::{AudioCodec, PendingReason};

use crate::{InputState, PrepareWait, codec::CodecPriming, error::DecodeResult};

/// Container-side demuxer trait.
///
/// Implementations parse a container (HLS-fmp4, file-mp4, MP3, OGG, …)
/// and emit raw codec frames with timing metadata. The codec layer
/// ([`crate::codec::FrameCodec`]) consumes those frames into PCM.
pub(crate) trait Demuxer: Send {
    /// Total duration if the container can compute one (HLS playlist
    /// total, mp4 `mvhd`, …); `None` for live or unbounded streams.
    fn duration(&self) -> Option<crate::DecoderDuration>;

    fn input_state(&self) -> InputState {
        InputState::Idle
    }

    /// Raw packet coordinate of native media zero; absent when the translation is unknown.
    fn media_origin(&self) -> Option<Duration> {
        None
    }

    /// Pull the next demuxed frame, borrowing the bytes from internal
    /// demuxer state. The caller must consume the frame (typically by
    /// passing it to a [`crate::codec::FrameCodec`]) before calling
    /// `next_frame` again — the `Frame<'_>` borrow scope ends with the
    /// next mutable call on `self`.
    ///
    /// # Errors
    ///
    /// Surfaces parser-level failures verbatim. Source-level pending
    /// states return `Ok(DemuxOutcome::Pending(_))`.
    fn next_frame(&mut self) -> DecodeResult<DemuxOutcome<'_>>;

    /// Borrow a frame using only resources prepared by `prepare_frame`.
    ///
    /// # Errors
    /// Returns the same frame errors as `next_frame`.
    fn next_frame_prepared(&mut self) -> DecodeResult<DemuxOutcome<'_>> {
        self.next_frame()
    }

    fn next_packet_prepared(&mut self) -> DecodeResult<(DemuxOutcome<'_>, PacketMetadata)> {
        let Poll::Ready(metadata) = self.packet_metadata() else {
            return Ok((
                DemuxOutcome::Pending(PendingReason::Retry),
                PacketMetadata::default(),
            ));
        };
        Ok((self.next_frame_prepared()?, metadata))
    }

    /// Pending publication retains the packet; a published missing mapping is optional identity.
    fn packet_metadata(&mut self) -> Poll<PacketMetadata> {
        Poll::Ready(PacketMetadata::default())
    }

    /// Prepare container storage and metadata outside the real-time decode core.
    /// Packet metadata describes this prepared packet before it is borrowed.
    ///
    /// # Errors
    /// Returns source, parser, or pool-budget failures encountered during preparation.
    fn prepare_frame(&mut self) -> DecodeResult<()> {
        Ok(())
    }

    fn prepare_frame_with_wait(&mut self, _wait: PrepareWait) -> DecodeResult<()> {
        self.prepare_frame()
    }

    /// Continue an unresolved seek, returning its settlement once.
    ///
    /// # Errors
    /// Returns source or parser failures from the same seek operation.
    fn prepare_seek(&mut self) -> DecodeResult<Option<DemuxSeekOutcome>> {
        Ok(None)
    }

    fn prepare_seek_with_wait(
        &mut self,
        _wait: PrepareWait,
    ) -> DecodeResult<Option<DemuxSeekOutcome>> {
        self.prepare_seek()
    }

    fn release_input(&mut self) -> InputState {
        InputState::Idle
    }

    /// Seek to `target`, backing off by `priming` for codec warm-up when supported.
    /// Android and Apple `AudioFile` may ignore pre-roll and return `PrerollHint::NotNeeded`.
    /// Returns the actual landing point or `PastEof` beyond the known extent.
    ///
    /// # Errors
    /// Surfaces parser-level seek failures verbatim.
    fn seek(&mut self, target: Duration, priming: CodecPriming) -> DecodeResult<DemuxSeekOutcome>;

    fn seek_with_wait(
        &mut self,
        target: Duration,
        priming: CodecPriming,
        _wait: PrepareWait,
    ) -> DecodeResult<DemuxSeekOutcome> {
        self.seek(target, priming)
    }

    /// Track-level metadata exposed by the container.
    fn track_info(&self) -> &TrackInfo;
}

/// Track-level metadata produced by [`Demuxer::track_info`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub(crate) struct TrackInfo {
    /// Audio codec carried by this track.
    pub(crate) codec: AudioCodec,
    /// Resolution of packet timestamps: one tick of the clock they are
    /// reported in, floored to whole nanoseconds. Zero when timestamps are
    /// derived from exact frame counts. Leads within one tick are treated
    /// as rounding, not as timeline gaps.
    pub(crate) packet_tick: Duration,
    /// Total track duration if available.
    pub(crate) duration: Option<crate::DecoderDuration>,
    /// Container-level gapless metadata — populated by demuxers that
    /// can extract it without consuming the decoder (MP4 `iTunSMPB`
    /// or track `elst`, FLAC `padded_sample_count`, etc.). `None` when
    /// the demuxer either skipped probing (gapless disabled) or saw no
    /// recognised source. Codec-level capture (`AppleCodec` `PrimeInfo`
    /// refresh, `Symphonia` `AudioDecoderOptions::gapless`) supplements
    /// this for codecs whose priming is not container-visible.
    pub(crate) gapless: Option<crate::gapless::DeclaredGapless>,
    /// Codec-specific extra data — `AudioSpecificConfig` (AAC),
    /// `STREAMINFO` (FLAC), `esds` cookie (Apple), etc. Empty when the
    /// codec needs no extra data.
    pub(crate) extra_data: Vec<u8>,
    /// Channel count.
    pub(crate) channels: u16,
    /// Decoded sample rate (Hz).
    pub(crate) sample_rate: u32,
}

/// One demuxed audio frame, borrowed from the demuxer's internal state.
/// The borrow lifetime is tied to the `&mut self` of the producing
/// `next_frame` call — the codec layer consumes it on the same loop
/// iteration, so the lifetime never escapes [`Demuxer::next_frame`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub(crate) struct Frame<'a> {
    /// Raw frame bytes — slice into the demuxer's owned buffer (mp4
    /// segment, Symphonia `Packet`, etc.). Zero-copy: never cloned.
    pub(crate) data: &'a [u8],
    /// Opaque per-packet metadata for codecs that need it for VBR
    /// decoding. Apple-native MP3 / ALAC paths pass a serialized
    /// `AudioStreamPacketDescription` here; the codec interprets the
    /// bytes. Demuxers without VBR descriptors leave this empty.
    /// Borrow lifetime mirrors `data`.
    pub(crate) packet_desc: &'a [u8],
    /// Frame duration.
    pub(crate) duration: Duration,
    /// Presentation time of this frame.
    pub(crate) pts: Duration,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PacketMetadata {
    pub(crate) segment_index: Option<u32>,
    pub(crate) variant_index: Option<usize>,
    pub(crate) source_bytes: u64,
}

impl From<kithara_stream::SegmentDescriptor> for PacketMetadata {
    fn from(segment: kithara_stream::SegmentDescriptor) -> Self {
        Self {
            segment_index: Some(segment.segment_index),
            variant_index: Some(segment.variant_index),
            source_bytes: 0,
        }
    }
}

/// Result of a [`Demuxer::next_frame`] call.
#[derive(Debug)]
pub(crate) enum DemuxOutcome<'a> {
    /// One frame demuxed. Caller routes it to the codec layer.
    Frame(Frame<'a>),
    /// No frame available right now — caller should re-poll later.
    Pending(PendingReason),
    /// Natural end of stream.
    Eof,
}

/// Result of a [`Demuxer::seek`] call.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub(crate) enum DemuxSeekOutcome {
    /// Accepted seek with no landing coordinate yet; continue through `prepare_seek`.
    Pending(PendingReason),
    /// Successfully landed inside the stream. `landed_at` is the
    /// authoritative target (≤ requested target). `landed_byte` is the
    /// optional byte-level cursor where playback continues.
    Landed {
        landed_at: Duration,
        landed_byte: Option<u64>,
        /// Codec priming hint.
        preroll: PrerollHint,
    },
    /// The seek target lies past the stream's end; `duration` is the
    /// total stream duration.
    PastEof { duration: Duration },
}

/// Timing and pending state for a packet retained in its demuxer's buffer.
#[cfg(symphonia_demuxer)]
pub(crate) enum PreparedPacket {
    Frame { pts: Duration, duration: Duration },
    Pending(PendingReason),
    Eof,
}

#[cfg(symphonia_demuxer)]
impl From<DemuxOutcome<'_>> for PreparedPacket {
    fn from(outcome: DemuxOutcome<'_>) -> Self {
        match outcome {
            DemuxOutcome::Frame(frame) => Self::Frame {
                pts: frame.pts,
                duration: frame.duration,
            },
            DemuxOutcome::Pending(reason) => Self::Pending(reason),
            DemuxOutcome::Eof => Self::Eof,
        }
    }
}

#[cfg(symphonia_demuxer)]
impl PreparedPacket {
    pub(crate) fn into_outcome<'a>(
        slot: &mut Option<Self>,
        data: &'a [u8],
        packet_desc: &'a [u8],
        retain_eof: bool,
    ) -> DemuxOutcome<'a> {
        match slot.take() {
            Some(Self::Frame { pts, duration }) => DemuxOutcome::Frame(Frame {
                data,
                packet_desc,
                duration,
                pts,
            }),
            Some(Self::Pending(reason)) => DemuxOutcome::Pending(reason),
            Some(Self::Eof) => {
                if retain_eof {
                    *slot = Some(Self::Eof);
                }
                DemuxOutcome::Eof
            }
            None => DemuxOutcome::Pending(PendingReason::Retry),
        }
    }

    pub(crate) fn poll_byte_metadata(
        slot: &Option<Self>,
        byte_map: Option<&dyn kithara_stream::ByteMap>,
        byte: impl FnOnce() -> Option<u64>,
    ) -> Poll<PacketMetadata> {
        let (Some(map), Some(Self::Frame { .. } | Self::Eof)) = (byte_map, slot) else {
            return Poll::Ready(PacketMetadata::default());
        };
        let Some(byte) = byte() else {
            return Poll::Ready(PacketMetadata::default());
        };
        map.poll_segment_at_byte(byte)
            .map(|segment| segment.map_or_else(PacketMetadata::default, PacketMetadata::from))
    }
}

#[cfg(all(test, symphonia_demuxer))]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn into_outcome_converts_frame_pending_eof_and_none() {
        let data = [1_u8, 2, 3];
        let packet_desc = [4_u8, 5];
        let pts = Duration::from_nanos(10);
        let duration = Duration::from_nanos(20);

        let mut slot = Some(PreparedPacket::Frame { pts, duration });
        match PreparedPacket::into_outcome(&mut slot, &data, &packet_desc, false) {
            DemuxOutcome::Frame(frame) => {
                assert_eq!(frame.pts, pts);
                assert_eq!(frame.duration, duration);
                assert_eq!(frame.data, &data);
                assert_eq!(frame.packet_desc, &packet_desc);
            }
            other => panic!("expected Frame, got {other:?}"),
        }
        assert!(slot.is_none());

        let mut slot = Some(PreparedPacket::Pending(PendingReason::Retry));
        match PreparedPacket::into_outcome(&mut slot, &data, &packet_desc, false) {
            DemuxOutcome::Pending(PendingReason::Retry) => {}
            other => panic!("expected Pending(Retry), got {other:?}"),
        }
        assert!(slot.is_none());

        let mut slot = Some(PreparedPacket::Eof);
        assert!(matches!(
            PreparedPacket::into_outcome(&mut slot, &data, &packet_desc, false),
            DemuxOutcome::Eof
        ));
        assert!(slot.is_none());

        let mut slot = Some(PreparedPacket::Eof);
        assert!(matches!(
            PreparedPacket::into_outcome(&mut slot, &data, &packet_desc, true),
            DemuxOutcome::Eof
        ));
        assert!(matches!(slot, Some(PreparedPacket::Eof)));

        let mut slot = None;
        assert!(matches!(
            PreparedPacket::into_outcome(&mut slot, &data, &packet_desc, false),
            DemuxOutcome::Pending(PendingReason::Retry)
        ));
        assert!(slot.is_none());
    }
}
