use std::{
    io::ErrorKind,
    num::NonZeroU16,
    sync::atomic::{AtomicU64, Ordering},
    task::Poll,
};

use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::{PendingReason, PrerollHint, ReaderControl};
use kithara_test_utils::kithara;
#[cfg(any(feature = "symphonia", feature = "android"))]
use symphonia_core::codecs::audio::AudioCodecParameters;
use symphonia_core::{
    codecs::CodecParameters,
    errors::Error as SymphoniaError,
    formats::{
        FormatId, FormatReader, SeekMode, SeekTo, SeekedTo, TrackType, well_known::FORMAT_ID_MP3,
    },
    units::{Duration as SymphoniaDuration, Time, TimeBase, Timestamp},
};

use super::{
    error::{classify_seek_err, from_symphonia, pending_reason},
    packets::{PacketLayout, Packets},
    track::{build_track_info, time_to_duration, timestamp_origin},
};
use crate::{
    CodecPriming, DecodeError, DecodeResult, InputState, PrepareWait,
    codec::seek_preroll,
    demuxer::{
        DemuxOutcome, DemuxSeekOutcome, Demuxer, Frame, PacketMetadata, PreparedPacket, TrackInfo,
    },
};

/// Demuxer adapter over Symphonia's [`FormatReader`].
pub(crate) struct SymphoniaDemuxer {
    /// Native parameters retain PCM storage width, endianness and ADPCM dialect.
    #[cfg(any(feature = "symphonia", feature = "android"))]
    pub(crate) native_params: AudioCodecParameters,
    format_reader: Packets,
    format: FormatId,
    byte_len_handle: Option<Arc<AtomicU64>>,
    prepared: Option<PreparedPacket>,
    byte_map: Option<Arc<dyn kithara_stream::ByteMap>>,
    /// Live byte cursor of the underlying media source. Populated by
    /// the [`super::super::symphonia::adapter::ReadSeekAdapter`] when
    /// the demuxer is built through that path; absent for synthetic
    /// readers in unit tests.
    byte_pos_handle: Option<Arc<AtomicU64>>,
    pending_seek: Option<CodecPriming>,
    /// Time base used to translate packet timestamps into wall-clock
    /// [`std::time::Duration`].
    time_base: TimeBase,
    /// Declared native origin translated to the public raw PCM basis.
    timestamp_origin: Timestamp,
    seek_start: Timestamp,
    media_origin: Option<Duration>,
    track_info: TrackInfo,
    track_id: u32,
    pub(crate) metadata: crate::TrackMetadata,
}

impl SymphoniaDemuxer {
    fn current_byte(&self) -> Option<u64> {
        self.format_reader.byte_pos().or_else(|| {
            self.byte_pos_handle
                .as_ref()
                .map(|h| h.load(Ordering::Acquire))
        })
    }

    fn dur_to_duration(&self, dur: SymphoniaDuration) -> DecodeResult<Duration> {
        self.time_base
            .calc_duration(dur)
            .and_then(time_to_duration)
            .ok_or(DecodeError::InvalidData {
                detail: "packet duration is outside the public time range",
            })
    }

    fn duration_to_native_timestamp(&self, duration: Duration) -> DecodeResult<Timestamp> {
        let seconds =
            i64::try_from(duration.as_secs()).map_err(|_| DecodeError::SeekOutOfRange {
                detail: "seek target is outside the native time range",
            })?;
        let time =
            Time::try_new(seconds, duration.subsec_nanos()).ok_or(DecodeError::SeekOutOfRange {
                detail: "seek target is outside the native time range",
            })?;
        let timestamp = self
            .time_base
            .calc_timestamp(time)
            .and_then(|timestamp| timestamp.get().checked_add(self.timestamp_origin.get()))
            .ok_or(DecodeError::SeekOutOfRange {
                detail: "seek timestamp overflows the native time range",
            })?;
        Ok(Timestamp::new(timestamp))
    }

    /// Build from an already-constructed `FormatReader`.
    ///
    /// The factory layer is responsible for wiring up the
    /// `Source -> MediaSource` adapter and probing the right reader
    /// for the container; `SymphoniaDemuxer` only deals with the
    /// post-bootstrap object.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::DecodeError`] when the reader exposes no
    /// audio track or the audio track's codec parameters are missing
    /// fields the demuxer needs (sample rate, channel count).
    pub(crate) fn from_reader_with_layout(
        format_reader: Box<dyn FormatReader>,
        byte_pos_handle: Option<Arc<AtomicU64>>,
        byte_map: Option<Arc<dyn kithara_stream::ByteMap>>,
        wav_block_align: Option<NonZeroU16>,
        control: ReaderControl,
    ) -> DecodeResult<Self> {
        let track = format_reader
            .default_track(TrackType::Audio)
            .ok_or(DecodeError::ProbeFailed)?
            .clone();
        let track_id = track.id;
        let Some(CodecParameters::Audio(native_params)) = &track.codec_params else {
            return Err(DecodeError::ProbeFailed);
        };
        let native_params = native_params.clone();
        let format = format_reader.format_info().format;
        let time_base = track.time_base.ok_or(DecodeError::InvalidData {
            detail: "audio track has no time base",
        })?;
        let track_info = build_track_info(&track, time_base, &native_params, format)?;
        let timestamp_origin = timestamp_origin(&track, format);
        let media_origin = Timestamp::ZERO
            .duration_from(timestamp_origin)
            .and_then(|duration| time_base.calc_duration(duration))
            .and_then(time_to_duration);
        let seek_start = if track.start_ts > Timestamp::ZERO {
            track.start_ts
        } else {
            timestamp_origin
        };
        let format_reader = Packets::new(
            format_reader,
            PacketLayout {
                track_id,
                params: &native_params,
                wav_block_align,
                byte_pos_handle: byte_pos_handle.clone(),
            },
            control,
        )?;
        Ok(Self {
            metadata: crate::TrackMetadata::default(),
            track_id,
            track_info,
            #[cfg(any(feature = "symphonia", feature = "android"))]
            native_params,
            time_base,
            timestamp_origin,
            seek_start,
            media_origin,
            byte_pos_handle,
            byte_map,
            format_reader,
            format,
            byte_len_handle: None,
            pending_seek: None,
            prepared: None,
        })
    }

    fn ts_to_duration(&self, ts: Timestamp) -> DecodeResult<Duration> {
        let duration = ts
            .duration_from(self.timestamp_origin)
            .ok_or(DecodeError::InvalidData {
                detail: "packet timestamp precedes its raw PCM origin",
            })?;
        self.dur_to_duration(duration)
    }
}

impl Demuxer for SymphoniaDemuxer {
    fn metadata(&self) -> crate::TrackMetadata {
        self.metadata.clone()
    }

    fn duration(&self) -> Option<crate::DecoderDuration> {
        self.track_info.duration
    }

    fn input_state(&self) -> InputState {
        self.format_reader.input_state()
    }

    fn media_origin(&self) -> Option<Duration> {
        self.media_origin
    }

    fn next_frame(&mut self) -> DecodeResult<DemuxOutcome<'_>> {
        self.prepare_frame()?;
        self.next_frame_prepared()
    }

    fn next_frame_prepared(&mut self) -> DecodeResult<DemuxOutcome<'_>> {
        Ok(match self.prepared.take() {
            Some(PreparedPacket::Frame { pts, duration }) => DemuxOutcome::Frame(Frame {
                pts,
                duration,
                data: self.format_reader.data(),
                packet_desc: &[],
            }),
            Some(PreparedPacket::Pending(reason)) => DemuxOutcome::Pending(reason),
            Some(PreparedPacket::Eof) => {
                self.prepared = Some(PreparedPacket::Eof);
                DemuxOutcome::Eof
            }
            None => DemuxOutcome::Pending(PendingReason::Retry),
        })
    }

    fn packet_metadata(&mut self) -> Poll<PacketMetadata> {
        let (Some(map), Some(byte), Some(PreparedPacket::Frame { .. } | PreparedPacket::Eof)) =
            (&self.byte_map, self.current_byte(), &self.prepared)
        else {
            return Poll::Ready(PacketMetadata::default());
        };
        map.poll_segment_at_byte(byte.saturating_sub(1))
            .map(|segment| segment.map_or_else(PacketMetadata::default, PacketMetadata::from))
    }

    fn prepare_frame(&mut self) -> DecodeResult<()> {
        self.prepare_frame_with_wait(PrepareWait::Wait)
    }

    fn prepare_frame_with_wait(&mut self, wait: PrepareWait) -> DecodeResult<()> {
        if !matches!(
            self.prepared,
            Some(PreparedPacket::Frame { .. } | PreparedPacket::Eof)
        ) {
            self.prepared = Some(self.read_frame(wait)?.into());
        }
        Ok(())
    }

    fn prepare_seek(&mut self) -> DecodeResult<Option<DemuxSeekOutcome>> {
        self.prepare_seek_with_wait(PrepareWait::Wait)
    }

    fn prepare_seek_with_wait(
        &mut self,
        wait: PrepareWait,
    ) -> DecodeResult<Option<DemuxSeekOutcome>> {
        let Some(priming) = self.pending_seek else {
            return Ok(None);
        };
        match self
            .format_reader
            .prepare_seek(wait)
            .map_err(|e| classify_seek_err(&e))?
        {
            Some(seeked) => {
                self.pending_seek = None;
                self.settle_seek(seeked, priming).map(Some)
            }
            None => Ok(Some(DemuxSeekOutcome::Pending(
                self.format_reader.pending_reason(),
            ))),
        }
    }

    fn release_input(&mut self) -> InputState {
        self.prepared = None;
        self.pending_seek = None;
        self.format_reader.release_input()
    }

    fn seek(&mut self, target: Duration, priming: CodecPriming) -> DecodeResult<DemuxSeekOutcome> {
        self.seek_with_wait(target, priming, PrepareWait::Wait)
    }

    fn seek_with_wait(
        &mut self,
        target: Duration,
        priming: CodecPriming,
        wait: PrepareWait,
    ) -> DecodeResult<DemuxSeekOutcome> {
        self.prepared = None;
        let backup_duration =
            seek_preroll(self.track_info.codec, self.track_info.sample_rate, &priming)
                .unwrap_or(Duration::ZERO);
        let seek_start = self
            .byte_map
            .as_ref()
            .and_then(|map| map.segment_after_byte(map.init_segment_range().end))
            .map_or(Ok(self.seek_start), |first| {
                self.duration_to_native_timestamp(first.decode_time)
                    .map(|timestamp| timestamp.max(self.seek_start))
            })?;
        if target < self.ts_to_duration(seek_start)? {
            return Err(DecodeError::SeekFailed {
                detail: "seek target precedes the retained track start",
            });
        }
        let effective_target = target.saturating_sub(backup_duration);
        if let Some(crate::DecoderDuration::MediaEnd(duration)) = self.track_info.duration
            && self
                .media_origin
                .and_then(|origin| origin.checked_add(duration))
                .is_some_and(|raw_end| target >= raw_end)
        {
            self.pending_seek = None;
            return Ok(DemuxSeekOutcome::PastEof { duration });
        }
        let seek_to = SeekTo::Timestamp {
            ts: self
                .duration_to_native_timestamp(effective_target)?
                .max(seek_start),
            track_id: self.track_id,
        };
        self.pending_seek = Some(priming);
        let seek_mode = self.seek_mode();
        match self
            .format_reader
            .seek(seek_mode, seek_to, wait)
            .map_err(|e| classify_seek_err(&e))?
        {
            Some(seeked) => {
                self.pending_seek = None;
                self.settle_seek(seeked, priming)
            }
            None => Ok(DemuxSeekOutcome::Pending(
                self.format_reader.pending_reason(),
            )),
        }
    }

    fn track_info(&self) -> &TrackInfo {
        &self.track_info
    }
}

impl SymphoniaDemuxer {
    #[kithara::probe]
    fn read_frame(&mut self, wait: PrepareWait) -> DecodeResult<DemuxOutcome<'_>> {
        loop {
            let packet = match self.format_reader.read(wait) {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(DemuxOutcome::Eof),
                Err(SymphoniaError::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                    return Ok(DemuxOutcome::Eof);
                }
                Err(error) => {
                    return pending_reason(&error).map_or_else(
                        || Err(from_symphonia(error)),
                        |reason| Ok(DemuxOutcome::Pending(reason)),
                    );
                }
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let pts = self.ts_to_duration(packet.pts)?;
            let duration = self.dur_to_duration(packet.dur)?;
            return Ok(DemuxOutcome::Frame(Frame {
                duration,
                pts,
                data: self.format_reader.data(),
                packet_desc: &[],
            }));
        }
    }

    fn seek_mode(&self) -> SeekMode {
        let known_byte_len = self
            .byte_len_handle
            .as_ref()
            .is_some_and(|handle| handle.load(Ordering::Acquire) > 0);
        if self.format == FORMAT_ID_MP3 && self.track_info.duration.is_some() && known_byte_len {
            SeekMode::Coarse
        } else {
            SeekMode::Accurate
        }
    }

    pub(crate) fn set_byte_len_handle(&mut self, handle: Option<Arc<AtomicU64>>) {
        self.byte_len_handle = handle;
    }

    /// Set encoder trim obtained from container metadata.
    pub(crate) const fn set_gapless(&mut self, gapless: Option<crate::gapless::DeclaredGapless>) {
        self.track_info.gapless = gapless;
    }

    #[cfg(feature = "symphonia")]
    pub(crate) fn set_mp4_presentations(
        &mut self,
        presentations: Vec<crate::mp4::Presentation>,
        gapless: bool,
    ) {
        if let Some(presentation) = presentations
            .into_iter()
            .find(|item| item.track_id == self.track_id)
        {
            self.media_origin = presentation.media_origin;
            if gapless {
                self.track_info.gapless = presentation.gapless;
            }
            if let Some(end) = presentation.media_end {
                self.track_info.duration = Some(crate::DecoderDuration::MediaEnd(end));
            }
        }
    }

    fn settle_seek(
        &mut self,
        seeked: SeekedTo,
        priming: CodecPriming,
    ) -> DecodeResult<DemuxSeekOutcome> {
        let landed_at = self.ts_to_duration(seeked.actual_ts)?;
        if let Some(crate::DecoderDuration::RawLength(duration)) = self.track_info.duration
            && landed_at >= duration
        {
            return Ok(DemuxSeekOutcome::PastEof { duration });
        }
        let landed_byte = self.current_byte();
        let preroll = match landed_byte {
            Some(lb) if priming.byte_margin > 0 => {
                PrerollHint::Required(lb.saturating_sub(priming.byte_margin))
            }
            _ => PrerollHint::NotNeeded,
        };
        Ok(DemuxSeekOutcome::Landed {
            landed_at,
            landed_byte,
            preroll,
        })
    }
}

#[cfg(all(test, feature = "symphonia", not(target_arch = "wasm32")))]
mod tests {
    use std::io::{self, ErrorKind, Read, Seek, SeekFrom};

    use kithara_stream::{NotReadyCause, PendingReason, StreamSeekPastEof};
    use kithara_test_fixtures::fixtures::tone_wav;
    use kithara_test_utils::kithara;
    use symphonia::{
        core::{
            errors::Error as SymphoniaError,
            formats::{FormatOptions, probe::Hint},
            io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
            meta::MetadataOptions,
        },
        default,
    };

    use super::*;

    /// Source modelling a reader that publishes an exact length and refuses
    /// any seek beyond it, the way the HLS session reader does once every
    /// segment size is known.
    struct PublishedEndSource {
        bytes: Vec<u8>,
        pos: u64,
    }

    impl PublishedEndSource {
        fn new(bytes: Vec<u8>) -> Self {
            Self { bytes, pos: 0 }
        }

        fn len(&self) -> u64 {
            u64::try_from(self.bytes.len()).unwrap_or(u64::MAX)
        }
    }

    impl Read for PublishedEndSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let start = usize::try_from(self.pos)
                .unwrap_or(usize::MAX)
                .min(self.bytes.len());
            let end = start.saturating_add(buf.len()).min(self.bytes.len());
            buf[..end - start].copy_from_slice(&self.bytes[start..end]);
            self.pos = u64::try_from(end).unwrap_or(u64::MAX);
            Ok(end - start)
        }
    }

    impl Seek for PublishedEndSource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            let len = self.len();
            let target = match pos {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::Current(delta) => i128::from(self.pos).saturating_add(i128::from(delta)),
                SeekFrom::End(delta) => i128::from(len).saturating_add(i128::from(delta)),
            };
            let target = u64::try_from(target).unwrap_or(u64::MAX);
            if target > len {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    StreamSeekPastEof::new(self.pos, len, target),
                ));
            }
            self.pos = target;
            Ok(target)
        }
    }

    impl MediaSource for PublishedEndSource {
        fn byte_len(&self) -> Option<u64> {
            Some(self.len())
        }

        fn is_seekable(&self) -> bool {
            true
        }
    }

    fn wav_demuxer(tone_wav: &[u8]) -> SymphoniaDemuxer {
        /// Tail withheld from the WAV fixture so the source publishes a length
        /// shorter than the header's frame count, the way a variant publishes
        /// only the segments whose sizes are already exact.
        const WITHHELD_TAIL_BYTES: usize = 4 * 1024;

        let mut bytes = tone_wav.to_vec();
        bytes.truncate(bytes.len() - WITHHELD_TAIL_BYTES);
        let source = PublishedEndSource::new(bytes);
        let stream = MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        hint.with_extension("wav");
        let format_reader = default::get_probe()
            .probe(
                &hint,
                stream,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .expect("WAV fixture must probe");
        SymphoniaDemuxer::from_reader_with_layout(
            format_reader,
            None,
            None,
            None,
            ReaderControl::new(None),
        )
        .expect("WAV demuxer must build")
    }

    #[kithara::test]
    fn physical_eof_precedes_a_truncated_wav_declared_extent(tone_wav: &'static [u8]) {
        let mut demuxer = wav_demuxer(tone_wav);
        let declared = demuxer.duration().expect("declared WAV extent");
        let mut end = Duration::ZERO;
        loop {
            match demuxer.next_frame().expect("physical WAV packet") {
                DemuxOutcome::Frame(frame) => end = frame.pts + frame.duration,
                DemuxOutcome::Eof => break,
                DemuxOutcome::Pending(reason) => panic!("resident WAV is pending: {reason:?}"),
            }
        }
        let crate::DecoderDuration::RawLength(declared) = declared else {
            panic!("WAV raw extent");
        };
        assert!(end > Duration::ZERO && end < declared);
        assert!(matches!(
            demuxer.next_frame().expect("settled physical EOF"),
            DemuxOutcome::Eof
        ));
    }

    #[kithara::test(native)]
    fn would_block_uses_source_pending_reason() {
        let error = SymphoniaError::IoError(io::Error::from(ErrorKind::WouldBlock));

        assert_eq!(
            pending_reason(&error),
            Some(PendingReason::NotReady(NotReadyCause::SourcePending))
        );
    }

    #[kithara::test]
    fn seek_preroll_aac_without_declared_priming_backs_off_by_warmup_access_units() {
        use kithara_platform::time::Duration;
        use kithara_stream::AudioCodec;
        use kithara_test_fixtures::assets::signal_profile_m4a_aac_44100_2ch;

        use crate::{
            codec::{CodecPriming, access_unit_frames, seek_warmup_access_units},
            demuxer::DemuxSeekOutcome,
            symphonia::FileOpen,
            test_pools::pools,
        };

        let bytes = signal_profile_m4a_aac_44100_2ch().bytes().to_vec();
        let (mut demuxer, _) = SymphoniaDemuxer::open_file(
            io::Cursor::new(bytes),
            FileOpen {
                byte_len_handle: None,
                byte_map: None,
                container: Some(kithara_stream::ContainerFormat::Mp4),
                hint: Some("m4a".to_string()),
                control: ReaderControl::new(None),
            },
            &pools(),
        )
        .expect("AAC M4A demuxer");

        let target = Duration::from_secs(3);
        let sr = demuxer.track_info().sample_rate;
        let warmup_frames =
            seek_warmup_access_units(AudioCodec::AacLc) * access_unit_frames(AudioCodec::AacLc);
        let expected_warmup = Duration::from_secs_f64(f64::from(warmup_frames) / f64::from(sr));

        let DemuxSeekOutcome::Landed { landed_at, .. } = demuxer
            .seek(target, CodecPriming::default())
            .expect("AAC seek")
        else {
            panic!("expected landed seek");
        };
        assert!(
            landed_at <= target.saturating_sub(expected_warmup),
            "expected landed_at ({landed_at:?}) <= {:?} (target {target:?} - warmup {expected_warmup:?})",
            target.saturating_sub(expected_warmup)
        );
    }

    mod raw_clock_tests {
        use std::{assert_matches, collections::VecDeque, io::Cursor};

        use kithara_mpa::MpaReader;
        use kithara_platform::time::Duration;
        use kithara_test_fixtures::assets::signal_profile_mp3_libmp3lame_44100_1ch;
        use kithara_test_utils::kithara;
        use symphonia_core::{
            errors::Result as SymphoniaResult,
            formats::{
                FormatInfo, FormatOptions, FormatReader, MediaInfo, SeekMode, SeekTo, SeekedTo,
                Track,
                well_known::{FORMAT_ID_MKV, FORMAT_ID_OGG},
            },
            io::{MediaSourceStream, MediaSourceStreamOptions},
            meta::Metadata,
            packet::Packet,
            units::{Duration as PacketDuration, Timestamp},
        };

        use super::SymphoniaDemuxer;
        use crate::{
            CodecPriming, DecodeError, Decoder, DecoderBackend, DecoderChunkOutcome, DecoderConfig,
            DecoderFactory, DecoderSeekOutcome,
            demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
            fmp4::test_layout::{FakeSegmented, aac_one},
            test_pools::pools,
        };

        fn reader() -> MpaReader<'static> {
            let source = Cursor::new(signal_profile_mp3_libmp3lame_44100_1ch().bytes().to_vec());
            let stream =
                MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
            MpaReader::try_new(stream, FormatOptions::default()).expect("MPEG fixture reader")
        }

        fn frame(demuxer: &mut SymphoniaDemuxer) -> (Duration, Duration, Vec<u8>) {
            match demuxer.next_frame().expect("fixture frame") {
                DemuxOutcome::Frame(frame) => (frame.pts, frame.duration, frame.data.to_vec()),
                _ => panic!("complete fixture must return a frame"),
            }
        }

        #[kithara::test]
        fn mpeg_head_and_positive_packets_keep_their_raw_pcm_positions() {
            let mut native = reader();
            let delay = native.tracks()[0].delay.expect("LAME delay");
            assert_eq!(delay, 1_105);
            let first = native
                .next_packet()
                .expect("first packet")
                .expect("first packet exists");
            let second = native
                .next_packet()
                .expect("second packet")
                .expect("second packet exists");
            assert_eq!(first.pts.get(), -i64::from(delay));
            assert_eq!(second.pts.get(), 47);
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader()),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("MPEG demuxer");
            let head = frame(&mut demuxer);
            let next = frame(&mut demuxer);
            assert_eq!(head.0, Duration::ZERO);
            assert_eq!(next.0, Duration::from_nanos(26_122_448));
            assert_eq!(head.1, Duration::from_nanos(26_122_448));
            assert_eq!(next.1, head.1);
            assert_eq!(head.2, first.data.as_ref());
            assert_eq!(next.2, second.data.as_ref());
        }

        #[kithara::test(native)]
        #[case::missing_position(None, false)]
        #[case::init_prefix(Some(0), false)]
        #[case::unmapped_position(Some(u64::MAX), false)]
        #[case::publication(Some(1), true)]
        fn permanent_mapping_absence_does_not_retain_a_packet(
            #[case] position: Option<u64>,
            #[case] publishing: bool,
            aac_one: (Vec<u8>, FakeSegmented),
        ) {
            let publication = aac_one.1.publishing.clone();
            publication.store(publishing, super::Ordering::Release);
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader()),
                position.map(|pos| super::Arc::new(super::AtomicU64::new(pos))),
                Some(super::Arc::new(aac_one.1)),
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("unmapped demuxer");
            demuxer.prepare_frame().expect("native packet");
            if publishing {
                for _ in 0..2 {
                    let (outcome, _) = demuxer.next_packet_prepared().expect("publication pending");
                    assert_matches!(
                        outcome,
                        DemuxOutcome::Pending(kithara_stream::PendingReason::Retry)
                    );
                }
                publication.store(false, super::Ordering::Release);
            }
            let (outcome, metadata) = demuxer.next_packet_prepared().expect("optional mapping");
            assert!(metadata.segment_index.is_none());
            let DemuxOutcome::Frame(frame) = outcome else {
                panic!("retained native packet");
            };
            let expected = reader()
                .next_packet()
                .expect("reference packet")
                .expect("first packet");
            assert_eq!(frame.data, expected.data.as_ref());
        }

        #[kithara::test]
        #[case::head(Duration::ZERO)]
        #[case::middle(Duration::from_millis(1_500))]
        #[case::end(Duration::from_millis(6_010))]
        fn mpeg_seek_translates_the_public_target_and_native_landing(#[case] target: Duration) {
            let mut native = reader();
            let delay = native.tracks()[0].delay.expect("LAME delay");
            let effective = target.saturating_sub(
                crate::codec::seek_preroll(
                    kithara_stream::AudioCodec::Mp3,
                    44_100,
                    &CodecPriming::default(),
                )
                .expect("MP3 seek pre-roll"),
            );
            let target_tick = i64::try_from(effective.as_nanos() * 44_100 / 1_000_000_000)
                .expect("fixture target tick");
            let expected = native
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp {
                        ts: Timestamp::new(target_tick - i64::from(delay)),
                        track_id: 0,
                    },
                )
                .expect("native reference seek");
            let packet = native
                .next_packet()
                .expect("native sought packet")
                .expect("sought packet exists");
            let raw_tick = u64::try_from(expected.actual_ts.get() + i64::from(delay))
                .expect("native raw landing");
            let expected_position = Duration::from_nanos(raw_tick * 1_000_000_000 / 44_100);
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader()),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("MPEG demuxer");
            let outcome = demuxer
                .seek(target, CodecPriming::default())
                .expect("public raw seek");
            let DemuxSeekOutcome::Landed { landed_at, .. } = outcome else {
                panic!("in-range fixture seek must land");
            };
            assert_eq!(landed_at, expected_position);
            let actual = frame(&mut demuxer);
            assert_eq!(actual.0, expected_position);
            assert_eq!(actual.2, packet.data.as_ref());
        }

        #[kithara::test]
        fn mpeg_seek_past_the_raw_end_remains_out_of_range() {
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader()),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("MPEG demuxer");
            assert!(matches!(
                demuxer.seek(Duration::from_secs(7), CodecPriming::default()),
                Err(DecodeError::SeekOutOfRange { .. })
            ));
        }

        #[kithara::test]
        #[case::xing_with_bytes(true)]
        #[case::xing_frames_only(false)]
        fn mp3_seek_with_xing_duration_and_unknown_byte_len_succeeds(
            #[case] xing_with_bytes: bool,
        ) {
            use std::sync::atomic::AtomicU64;

            let bytes = if xing_with_bytes {
                signal_profile_mp3_libmp3lame_44100_1ch().bytes().to_vec()
            } else {
                let mut frame = vec![0_u8; 417];
                frame[..3].copy_from_slice(&[0xff, 0xfb, 0x90]);
                let mut xing = frame.clone();
                let frames = 200_u32;
                xing[36..40].copy_from_slice(b"Xing");
                xing[40..44].copy_from_slice(&1_u32.to_be_bytes());
                xing[44..48].copy_from_slice(&frames.to_be_bytes());
                let mut out = xing;
                for _ in 0..frames {
                    out.extend_from_slice(&frame);
                }
                out
            };
            let total_len = u64::try_from(bytes.len()).expect("fixture length fits u64");
            let media = kithara_stream::MediaInfo::builder()
                .codec(kithara_stream::AudioCodec::Mp3)
                .container(kithara_stream::ContainerFormat::MpegAudio)
                .build();
            let config = DecoderConfig::<kithara_resampler::NoResamplerBackend, _>::builder()
                .backend(DecoderBackend::Symphonia)
                .byte_len_handle(super::Arc::new(AtomicU64::new(0)))
                .gapless(false)
                .pools(pools())
                .build();
            let mut decoder =
                DecoderFactory::create_from_media_info(Cursor::new(bytes), &media, config)
                    .expect("MP3 decoder opens with unknown byte length");
            assert!(decoder.duration().is_some());

            let mut decoded = Duration::ZERO;
            while decoded < Duration::from_secs(1) {
                match decoder.next_chunk().expect("initial MP3 chunk") {
                    DecoderChunkOutcome::Chunk(chunk) => decoded = chunk.meta.end_timestamp,
                    other => panic!("complete fixture must decode cleanly: {other:?}"),
                }
            }

            let back = decoder
                .seek(Duration::from_millis(500))
                .expect("backward seek succeeds while byte_len is unknown");
            assert!(matches!(back, DecoderSeekOutcome::Landed { .. }));
            let DecoderChunkOutcome::Chunk(chunk) =
                decoder.next_chunk().expect("post-back-seek read")
            else {
                panic!("backward seek must decode a PCM chunk");
            };
            assert!(chunk.frames() > 0);
            assert!(chunk.samples.iter().all(|s| s.is_finite()));

            let fwd = decoder
                .seek(Duration::from_secs(2))
                .expect("forward seek succeeds while byte_len is unknown");
            assert!(matches!(fwd, DecoderSeekOutcome::Landed { .. }));
            let DecoderChunkOutcome::Chunk(chunk) =
                decoder.next_chunk().expect("post-fwd-seek read")
            else {
                panic!("forward seek must decode a PCM chunk");
            };
            assert!(chunk.frames() > 0);

            decoder.update_byte_len(total_len);
            let settled = decoder
                .seek(Duration::from_millis(750))
                .expect("seek continues to succeed after byte_len is populated");
            assert!(matches!(settled, DecoderSeekOutcome::Landed { .. }));
            let DecoderChunkOutcome::Chunk(chunk) =
                decoder.next_chunk().expect("post-known-len seek read")
            else {
                panic!("known-len seek must decode a PCM chunk");
            };
            assert!(chunk.frames() > 0);
        }

        fn implicit_sbr_decoder() -> Box<dyn Decoder> {
            let bytes = kithara_test_fixtures::assets::signal_profile_m4a_aac_44100_2ch()
                .bytes()
                .to_vec();
            let info = kithara_stream::MediaInfo::builder()
                .codec(kithara_stream::AudioCodec::AacLc)
                .container(kithara_stream::ContainerFormat::Mp4)
                .sample_rate(44_100)
                .channels(2)
                .build();
            DecoderFactory::create_from_media_info(
                Cursor::new(bytes),
                &info,
                DecoderConfig::<kithara_resampler::NoResamplerBackend, _>::builder()
                    .backend(DecoderBackend::Symphonia)
                    .pools(pools())
                    .gapless(true)
                    .build(),
            )
            .expect("M4A decoder")
        }

        #[kithara::test]
        fn media_end_is_compared_on_the_raw_packet_clock() {
            let mut decoder = implicit_sbr_decoder();
            let outcome = decoder
                .seek(Duration::from_millis(6_010))
                .expect("seek inside the raw presentation");

            assert!(
                !matches!(outcome, DecoderSeekOutcome::PastEof { .. }),
                "6.010 s precedes 6 s plus the 1,024-frame media origin"
            );
        }

        #[kithara::test]
        fn media_end_past_eof_parks_the_next_chunk_at_eof() {
            let mut decoder = implicit_sbr_decoder();
            let outcome = decoder
                .seek(Duration::from_secs(7))
                .expect("seek beyond the raw presentation");

            assert!(matches!(
                outcome,
                DecoderSeekOutcome::PastEof { duration } if duration == Duration::from_secs(6)
            ));
            assert!(matches!(
                decoder.next_chunk().expect("read after PastEof"),
                DecoderChunkOutcome::Eof
            ));
        }

        struct ScriptedReader {
            inner: Box<dyn FormatReader>,
            tracks: Vec<Track>,
            packets: VecDeque<Packet>,
            format: FormatInfo,
        }

        impl FormatReader for ScriptedReader {
            fn format_info(&self) -> &FormatInfo {
                &self.format
            }

            fn next_packet(&mut self) -> SymphoniaResult<Option<Packet>> {
                Ok(self.packets.pop_front())
            }

            fn tracks(&self) -> &[Track] {
                &self.tracks
            }

            delegate::delegate! {
                to self.inner {
                    fn media_info(&self) -> &MediaInfo;
                    fn metadata(&mut self) -> Metadata<'_>;
                    fn seek(&mut self, mode: SeekMode, to: SeekTo) -> SymphoniaResult<SeekedTo>;
                    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
                    where
                        Self: 's,;
                }
            }
        }

        fn scripted(format: FormatInfo, timestamps: &[i64]) -> SymphoniaDemuxer {
            let packets = timestamps
                .iter()
                .map(|&timestamp| {
                    Packet::new(
                        0,
                        Timestamp::new(timestamp),
                        PacketDuration::new(882),
                        vec![1],
                    )
                })
                .collect();
            let inner = reader();
            let tracks = inner.tracks().to_vec();
            SymphoniaDemuxer::from_reader_with_layout(
                Box::new(ScriptedReader {
                    inner: Box::new(inner),
                    tracks,
                    packets,
                    format,
                }),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("scripted demuxer")
        }

        #[kithara::test]
        fn non_mpeg_mp3_keeps_its_nonzero_start_and_real_pts_gap() {
            let mut format = *reader().format_info();
            format.format = FORMAT_ID_MKV;
            let mut demuxer = scripted(format, &[30_870, 44_100]);
            let first = frame(&mut demuxer);
            let second = frame(&mut demuxer);
            assert_eq!(first.0, Duration::from_millis(700));
            assert_eq!(second.0, Duration::from_secs(1));
            assert_eq!(first.1, Duration::from_millis(20));
            assert_eq!(second.0 - first.0 - first.1, Duration::from_millis(280));
        }

        #[kithara::test]
        fn a_packet_before_its_declared_origin_returns_invalid_data() {
            let format = *reader().format_info();
            let mut demuxer = scripted(format, &[-1_106]);
            assert!(matches!(
                demuxer.next_frame(),
                Err(DecodeError::InvalidData { .. })
            ));
        }

        #[kithara::test]
        fn positive_ogg_start_preserves_absolute_pts_and_real_gap() {
            let bytes =
                kithara_test_fixtures::assets::signal_profile_ogg_vorbis_44100_2ch().bytes();
            let stream = MediaSourceStream::new(
                Box::new(Cursor::new(bytes.to_vec())),
                MediaSourceStreamOptions::default(),
            );
            let inner =
                symphonia::default::formats::OggReader::try_new(stream, FormatOptions::default())
                    .expect("Ogg metadata reader");
            let format = *inner.format_info();
            assert_eq!(format.format, FORMAT_ID_OGG);
            let mut tracks = inner.tracks().to_vec();
            let track = tracks.first_mut().expect("Ogg audio track");
            let track_id = track.id;
            track.start_ts = Timestamp::new(30_870);
            track.num_frames = Some(44_982);
            track.padding = Some(576);
            let packets = [30_870, 44_100]
                .into_iter()
                .map(|pts| {
                    Packet::new(
                        track_id,
                        Timestamp::new(pts),
                        PacketDuration::new(882),
                        vec![1],
                    )
                })
                .collect();
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(ScriptedReader {
                    inner: Box::new(inner),
                    tracks,
                    packets,
                    format,
                }),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("positive-origin Ogg demuxer");
            let first = frame(&mut demuxer);
            let second = frame(&mut demuxer);
            assert_eq!(first.0, Duration::from_millis(700));
            assert_eq!(second.0, Duration::from_secs(1));
            assert_eq!(second.0 - first.0 - first.1, Duration::from_millis(280));
            assert_eq!(
                demuxer.duration(),
                Some(crate::DecoderDuration::MediaEnd(Duration::from_millis(
                    1_020
                )))
            );
        }
    }

    mod ogg_raw_clock_tests {
        use std::{io::Cursor, sync::atomic::AtomicU64};

        use kithara_platform::{sync::Arc, time::Duration};
        use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
        use kithara_test_fixtures::assets::{
            signal_profile_ogg_vorbis_44100_2ch, signal_profile_opus_libopus_48000_2ch,
        };
        use kithara_test_utils::kithara;
        use symphonia::default::formats::OggReader;
        use symphonia_core::{
            formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType},
            io::{MediaSourceStream, MediaSourceStreamOptions},
            units::Timestamp,
        };

        use super::SymphoniaDemuxer;
        use crate::{
            CodecPriming, DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderDuration,
            DecoderFactory, PcmOrigin,
            demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
            test_pools::{TestPools, pools},
        };

        fn reader(bytes: &'static [u8]) -> OggReader<'static> {
            let stream = MediaSourceStream::new(
                Box::new(Cursor::new(bytes.to_vec())),
                MediaSourceStreamOptions::default(),
            );
            OggReader::try_new(stream, FormatOptions::default()).expect("real Ogg reader")
        }

        fn duration(frames: u64, rate: u32) -> Duration {
            Duration::from_nanos(frames * 1_000_000_000 / u64::from(rate))
        }

        #[kithara::test]
        fn ogg_duration_is_resolved_when_the_opening_length_snapshot_is_unknown() {
            let bytes = signal_profile_ogg_vorbis_44100_2ch().bytes();
            let config =
                DecoderConfig::<kithara_resampler::NoResamplerBackend, TestPools>::builder()
                    .backend(DecoderBackend::Symphonia)
                    .byte_len_handle(Arc::new(AtomicU64::new(0)))
                    .pools(pools())
                    .build();
            let media = MediaInfo::builder()
                .codec(AudioCodec::Vorbis)
                .container(ContainerFormat::Ogg)
                .build();
            let decoder =
                DecoderFactory::create_from_media_info(Cursor::new(bytes), &media, config)
                    .expect("Ogg decoder opens");
            assert_eq!(
                decoder.duration(),
                Some(DecoderDuration::MediaEnd(duration(264_640, 44_100))),
                "seekable Ogg must establish its terminal granule before playback"
            );
        }

        #[kithara::test]
        #[case::vorbis(signal_profile_ogg_vorbis_44100_2ch().bytes(), 44_100, -1_024, 1_024, 576, 264_640, (266_240, DecoderDuration::MediaEnd(duration(264_640, 44_100))))]
        #[case::opus(signal_profile_opus_libopus_48000_2ch().bytes(), 48_000, 0, 312, 648, 288_312, (288_960, DecoderDuration::RawLength(duration(288_960, 48_000))))]
        #[kithara::hang_watchdog]
        fn ogg_declared_origin_and_raw_extent_match_real_packet_geometry(
            #[case] bytes: &'static [u8],
            #[case] rate: u32,
            #[case] origin: i64,
            #[case] delay: u32,
            #[case] padding: u32,
            #[case] native_end: u64,
            #[case] extent: (u64, DecoderDuration),
        ) {
            let (raw_extent, expected_duration) = extent;
            let mut native = reader(bytes);
            let track = native
                .default_track(TrackType::Audio)
                .expect("Ogg audio track")
                .clone();
            assert_eq!(
                track.start_ts.get(),
                origin,
                "Ogg fixture prefix: {:?}",
                &bytes[..bytes.len().min(512)]
            );
            assert_eq!(track.delay, Some(delay));
            assert_eq!(track.padding, Some(padding));
            assert_eq!(track.num_frames, Some(native_end));
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader(bytes)),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("Ogg demuxer");
            let mut coded_frames = 0u64;
            let mut index = 0;
            while let Some(packet) = native.next_packet().expect("Ogg packet") {
                hang_tick!();
                let expected_raw =
                    u64::try_from(packet.pts.get() - origin).expect("raw packet point");
                coded_frames += packet.dur.get() + packet.trim_start.get() + packet.trim_end.get();
                let outcome = demuxer.next_frame();
                let frame = match outcome {
                    Ok(DemuxOutcome::Frame(frame)) => frame,
                    other => panic!(
                        "Ogg raw frame index={index} native_pts={} origin={origin} delay={delay} \
                         padding={padding} native_end={native_end} raw_extent={raw_extent}: {other:?}",
                        packet.pts.get(),
                    ),
                };
                assert_eq!(frame.pts, duration(expected_raw, rate));
                assert_eq!(frame.duration, duration(packet.dur.get(), rate));
                assert_eq!(frame.data, packet.data.as_ref());
                hang_reset!();
                index += 1;
            }
            assert!(matches!(
                demuxer.next_frame().expect("Ogg EOF"),
                DemuxOutcome::Eof
            ));
            assert_eq!(coded_frames, raw_extent);
            assert_eq!(demuxer.duration(), Some(expected_duration));
        }

        #[kithara::test]
        #[case::vorbis_zero(signal_profile_ogg_vorbis_44100_2ch().bytes(), 44_100, -1_024, Duration::ZERO)]
        #[case::vorbis_middle(signal_profile_ogg_vorbis_44100_2ch().bytes(), 44_100, -1_024, Duration::from_millis(1_500))]
        #[case::vorbis_end(signal_profile_ogg_vorbis_44100_2ch().bytes(), 44_100, -1_024, Duration::from_millis(5_900))]
        #[case::opus_zero(signal_profile_opus_libopus_48000_2ch().bytes(), 48_000, 0, Duration::ZERO)]
        #[case::opus_middle(signal_profile_opus_libopus_48000_2ch().bytes(), 48_000, 0, Duration::from_millis(1_500))]
        #[case::opus_end(signal_profile_opus_libopus_48000_2ch().bytes(), 48_000, 0, Duration::from_millis(5_900))]
        fn ogg_raw_seek_preserves_native_landing_and_packet(
            #[case] bytes: &'static [u8],
            #[case] rate: u32,
            #[case] origin: i64,
            #[case] target: Duration,
        ) {
            let mut native = reader(bytes);
            let track_id = native
                .default_track(TrackType::Audio)
                .expect("Ogg audio track")
                .id;
            let target_tick = i64::try_from(target.as_nanos() * u128::from(rate) / 1_000_000_000)
                .expect("Ogg seek target");
            let expected = native
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp {
                        ts: Timestamp::new(target_tick + origin),
                        track_id,
                    },
                )
                .expect("native Ogg seek");
            let packet = native
                .next_packet()
                .expect("sought Ogg packet")
                .expect("sought packet exists");
            let raw_landing =
                u64::try_from(expected.actual_ts.get() - origin).expect("raw landing");
            let mut demuxer = SymphoniaDemuxer::from_reader_with_layout(
                Box::new(reader(bytes)),
                None,
                None,
                None,
                kithara_stream::ReaderControl::new(None),
            )
            .expect("Ogg demuxer");
            let outcome = demuxer
                .seek(target, CodecPriming::default())
                .expect("raw Ogg seek");
            let DemuxSeekOutcome::Landed { landed_at, .. } = outcome else {
                panic!("supported Ogg seek must land");
            };
            assert_eq!(landed_at, duration(raw_landing, rate));
            let DemuxOutcome::Frame(frame) = demuxer.next_frame().expect("sought raw Ogg frame")
            else {
                panic!("sought Ogg packet must remain readable");
            };
            let raw_packet = u64::try_from(packet.pts.get() - origin).expect("sought raw packet");
            assert_eq!(frame.pts, duration(raw_packet, rate));
            assert_eq!(frame.data, packet.data.as_ref());
        }

        #[kithara::hang_watchdog]
        fn assert_pcm_geometry(
            bytes: &'static [u8],
            codec: AudioCodec,
            rate: u32,
            raw_extent: u64,
            first_frame: u64,
            emitted_frames: u64,
            expected_duration: DecoderDuration,
        ) {
            let config =
                DecoderConfig::<kithara_resampler::NoResamplerBackend, TestPools>::builder()
                    .backend(DecoderBackend::Symphonia)
                    .gapless(true)
                    .pools(pools())
                    .build();
            let media = MediaInfo::builder()
                .codec(codec)
                .container(ContainerFormat::Ogg)
                .build();
            let mut decoder =
                DecoderFactory::create_from_media_info(Cursor::new(bytes.to_vec()), &media, config)
                    .expect("real Ogg codec");
            assert_eq!(decoder.duration(), Some(expected_duration));
            let mut frames = 0u64;
            loop {
                hang_tick!();
                match decoder.next_chunk().expect("real Ogg PCM") {
                    DecoderChunkOutcome::Chunk(chunk) => {
                        let expected_frame = first_frame + frames;
                        assert_eq!(chunk.meta.frame_offset, expected_frame);
                        assert!(
                            chunk
                                .meta
                                .timestamp
                                .abs_diff(duration(expected_frame, rate))
                                <= Duration::from_nanos(1)
                        );
                        assert_eq!(
                            chunk.samples.len(),
                            chunk.frames() * usize::from(chunk.meta.spec.channels())
                        );
                        assert!(chunk.samples.iter().all(|sample| sample.is_finite()));
                        frames += u64::from(chunk.meta.frames);
                        hang_reset!();
                    }
                    DecoderChunkOutcome::Advanced => continue,
                    DecoderChunkOutcome::Eof => break,
                    DecoderChunkOutcome::Pending(reason) => {
                        panic!("complete Ogg PCM is pending: {reason:?}")
                    }
                }
            }
            assert_eq!(
                decoder.initial_pcm_origin().map(PcmOrigin::position),
                Some(duration(first_frame, rate))
            );
            assert_eq!(frames, emitted_frames);
            assert_eq!(first_frame + frames, raw_extent);
        }

        #[kithara::test]
        fn vorbis_overlap_stays_with_the_codec_on_the_declared_raw_clock() {
            assert_pcm_geometry(
                signal_profile_ogg_vorbis_44100_2ch().bytes(),
                AudioCodec::Vorbis,
                44_100,
                266_240,
                1_024,
                265_216,
                DecoderDuration::MediaEnd(duration(264_640, 44_100)),
            );
        }

        #[cfg(feature = "opus")]
        #[kithara::test]
        fn opus_pre_skip_stays_outside_the_codec_on_the_declared_raw_clock() {
            assert_pcm_geometry(
                signal_profile_opus_libopus_48000_2ch().bytes(),
                AudioCodec::Opus,
                48_000,
                288_960,
                0,
                288_960,
                DecoderDuration::RawLength(duration(288_960, 48_000)),
            );
        }
    }
}
