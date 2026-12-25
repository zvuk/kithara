use std::{
    io::{Seek, SeekFrom},
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
    task::Poll,
};

use kithara_apple::audio_toolbox::{
    AUDIO_FORMAT_MPEG4_AAC_HE, AUDIO_FORMAT_MPEG4_AAC_HE_V2, AudioStreamBasicDescription,
    AudioStreamPacketDescription, pod_to_vec, pod_write_to_slice,
};
use kithara_bufpool::{ByteBuffer, HasPool, PoolRegion};
use kithara_platform::{sync::Arc, time::Duration};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount};
use kithara_stream::{AudioCodec, ByteMap, ContainerFormat, PendingReason, PrerollHint};
use num_traits::ToPrimitive;

use super::{consts, converter::derive_aac_asbd_from_esds, file::AppleAudioFile, flac::StreamInfo};
use crate::{
    codec::CodecPriming,
    demuxer::{
        DemuxOutcome, DemuxSeekOutcome, Demuxer, Frame, PacketMetadata, PreparedPacket, TrackInfo,
    },
    error::{DecodeError, DecodeResult},
    traits::BoxedSource,
    types::checked_audio_spec,
};

fn sample_rate_from_asbd(rate: f64) -> Option<u32> {
    if !rate.is_finite() || rate <= 0.0 || rate > f64::from(u32::MAX) {
        return None;
    }
    rate.to_u32()
}

/// [`Demuxer`] over [`AppleAudioFile`] for standalone
/// container formats. Wires WAV/PCM, FLAC, AAC (M4A/ADTS), and ALAC
/// (M4A/CAF); extends through other file-type hints.
///
/// The [`AppleAudioFile`] packet descriptor (a `#[repr(C)]` POD) is
/// serialized into `last_packet_desc_blob` and exposed to the codec
/// layer through `Frame::packet_desc`. CBR codecs ignore it; VBR
/// codecs reinterpret the bytes back into
/// [`AudioStreamPacketDescription`].
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(crate) struct AppleAudioFileDemuxer {
    file: AppleAudioFile,
    metadata: crate::TrackMetadata,
    read_buf: ByteBuffer,
    /// Authoritative source byte length shared with the pipeline; `None` or zero is unknown.
    /// Together with track duration, it estimates seek positions when native
    /// packet-to-byte translation is unavailable or unsafe to extend.
    byte_len: Option<Arc<AtomicU64>>,
    #[field(set(chain = false), vis = "pub(crate)")]
    byte_map: Option<Arc<dyn ByteMap>>,
    /// `Some(packets_per_call)` for CBR (`LinearPCM`) - every `next_frame`
    /// issues one batched `audio_file_read_packet_data` for that many
    /// packets. `None` for VBR: one packet per call so
    /// each `Frame` carries its own `AudioStreamPacketDescription`.
    cbr_batch_packets: Option<u32>,
    prepared: Option<PreparedPacket>,
    total_packets: Option<u64>,
    track_info: TrackInfo,
    last_packet_desc_blob: [u8; size_of::<AudioStreamPacketDescription>()],
    frames_per_packet: u32,
    next_packet: u64,
    last_read_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SourceOpenMode {
    Complete,
    Streaming,
    Segmented(u64),
}

impl AppleAudioFileDemuxer {
    /// Target ~16 `KiB` per CBR read. This amortises source `wait_range` cost
    /// on streams (HLS) while keeping the in-flight buffer bounded.
    pub(super) const CBR_BATCH_TARGET_BYTES: u32 = 16 * 1024;

    fn audio_spec(&self) -> DecodeResult<AudioSpec> {
        checked_audio_spec(
            ChannelLayout::unspecified(self.track_info.channels),
            self.track_info.sample_rate,
            "apple.audio_file",
        )
    }

    /// Estimate the resume byte offset after a seek landed at `landed_at`.
    /// Scales total byte length by `landed_at / duration`. Returns `None`
    /// unless total bytes and positive duration are known. Callers that get
    /// `None` leave the stream cursor unchanged.
    fn estimate_landed_byte(&self, landed_at: Duration) -> Option<u64> {
        let total_bytes = self.byte_len.as_ref()?.load(Ordering::Acquire);
        if total_bytes == 0 {
            return None;
        }
        let crate::DecoderDuration::RawLength(duration) = self.track_info.duration? else {
            return None;
        };
        let total = duration.as_nanos();
        if total == 0 {
            return None;
        }
        let landed = landed_at.as_nanos().min(total);
        let byte = u128::from(total_bytes).saturating_mul(landed) / total;
        Some(u64::try_from(byte).unwrap_or(total_bytes).min(total_bytes))
    }

    /// Single source of truth: maps `(codec, container)` to the
    /// `kAudioFileXxxType` four-cc hint `AudioFileServices` needs.
    /// Returns `None` if Apple's standalone path cannot handle the combination.
    /// The factory checks [`Self::supports`] before dispatch. Each new codec
    /// and container pair needs one match arm here.
    const fn file_type_id(codec: AudioCodec, container: ContainerFormat) -> Option<u32> {
        Some(match (codec, container) {
            (AudioCodec::Pcm, ContainerFormat::Wav) => consts::FILE_WAVE_TYPE,
            (AudioCodec::Pcm, ContainerFormat::Aiff) => consts::FILE_AIFF_TYPE,
            (AudioCodec::Pcm | AudioCodec::Alac, ContainerFormat::Caf) => consts::FILE_CAF_TYPE,
            (AudioCodec::Flac, ContainerFormat::Flac) => consts::FILE_FLAC_TYPE,
            (AudioCodec::Flac, ContainerFormat::Mp4)
            | (
                AudioCodec::Alac | AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2,
                ContainerFormat::Mp4 | ContainerFormat::Fmp4,
            ) => consts::FILE_M4A_TYPE,
            (
                AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2,
                ContainerFormat::Adts,
            ) => consts::FILE_AAC_ADTS_TYPE,
            _ => return None,
        })
    }

    /// Streaming FLAC and segmented PCM skip the eager packet-count query so an unavailable
    /// tail cannot freeze a partial packet table. FLAC retains STREAMINFO duration and bounds.
    fn open<S>(
        mut source: BoxedSource,
        hint: Option<u32>,
        codec: AudioCodec,
        open_mode: SourceOpenMode,
        pools: &PoolRegion<S>,
    ) -> DecodeResult<Self>
    where
        S: HasPool<u8>,
    {
        let metadata = crate::metadata::extract(&mut *source, pools)?;
        let origin = source.stream_position()?;
        let pcm_data_bytes = Self::pcm_data_bytes(&mut source, hint, codec, open_mode);
        source
            .seek(SeekFrom::Start(origin))
            .map_err(DecodeError::backend)?;
        let pcm_data_bytes = pcm_data_bytes?;
        let file = Self::open_file(source, origin, hint, codec, open_mode, pools)?;
        let asbd = file.data_format;
        Self::validate_codec(codec, asbd.format_id)?;
        let total_packets = Self::packet_count(&file, pcm_data_bytes)?;
        let resolved = Self::resolve_asbd(&file, codec, asbd, total_packets)?;

        let (cbr_batch_packets, buf_cap) =
            Self::read_buffer_geometry(&file, &resolved.asbd, resolved.flac_info)?;

        Ok(Self {
            metadata,
            file,
            track_info: resolved.track_info,
            total_packets,
            frames_per_packet: resolved.frames_per_packet,
            cbr_batch_packets,
            read_buf: pools.get_with_len::<u8>(buf_cap)?,
            last_read_len: 0,
            prepared: None,
            last_packet_desc_blob: [0u8; size_of::<AudioStreamPacketDescription>()],
            next_packet: 0,
            byte_len: None,
            byte_map: None,
        })
    }

    fn open_file<S: HasPool<u8>>(
        source: BoxedSource,
        origin: u64,
        hint: Option<u32>,
        codec: AudioCodec,
        open_mode: SourceOpenMode,
        pools: &PoolRegion<S>,
    ) -> DecodeResult<AppleAudioFile> {
        match (open_mode, codec) {
            (SourceOpenMode::Segmented(end), _) => {
                let end = end.checked_sub(origin).ok_or(DecodeError::InvalidData {
                    detail: "apple.audio_file: source cursor is past the end",
                })?;
                AppleAudioFile::open_segmented(source, hint, end, pools, origin)
            }
            (SourceOpenMode::Streaming, AudioCodec::Pcm)
            | (SourceOpenMode::Streaming, AudioCodec::Flac)
                if codec == AudioCodec::Pcm || hint == Some(consts::FILE_FLAC_TYPE) =>
            {
                AppleAudioFile::open_sized_streaming(source, hint, pools)
            }
            _ => AppleAudioFile::open(source, hint, pools),
        }
    }

    /// [`Self::open_for_with_mode_and_pool`] on the test pools.
    #[cfg(test)]
    pub(crate) fn open_for_with_mode(
        source: BoxedSource,
        codec: AudioCodec,
        container: Option<ContainerFormat>,
        open_mode: SourceOpenMode,
    ) -> DecodeResult<Self> {
        let pools = crate::test_pools::pools();
        Self::open_for_with_mode_and_pool(source, codec, container, open_mode, &pools)
    }

    /// Open a track for the given `(codec, container)` pair, picking the
    /// `AudioFileServices` file-type hint internally. The caller is
    /// expected to have checked [`Self::supports`] (the factory does);
    /// unsupported combinations return [`DecodeError::UnsupportedCodec`].
    pub(crate) fn open_for_with_mode_and_pool<S>(
        source: BoxedSource,
        codec: AudioCodec,
        container: Option<ContainerFormat>,
        open_mode: SourceOpenMode,
        pools: &PoolRegion<S>,
    ) -> DecodeResult<Self>
    where
        S: HasPool<u8>,
    {
        let hint = container
            .and_then(|c| Self::file_type_id(codec, c))
            .ok_or(DecodeError::UnsupportedCodec { codec })?;
        Self::open(source, Some(hint), codec, open_mode, pools)
    }

    fn packet_count(
        file: &AppleAudioFile,
        pcm_data_bytes: Option<u64>,
    ) -> DecodeResult<Option<u64>> {
        let asbd = file.data_format;
        Ok(match pcm_data_bytes {
            Some(bytes) => {
                let packet_bytes = u64::from(asbd.bytes_per_packet);
                let packet_frames = u64::from(asbd.frames_per_packet);
                let frame_bytes = u64::from(asbd.bytes_per_frame);
                if packet_bytes == 0
                    || packet_frames == 0
                    || frame_bytes == 0
                    || frame_bytes.checked_mul(packet_frames) != Some(packet_bytes)
                    || !bytes.is_multiple_of(packet_bytes)
                {
                    return Err(DecodeError::InvalidData {
                        detail: "apple.audio_file: WAV data does not match native PCM packet geometry",
                    });
                }
                Some(bytes / packet_bytes)
            }
            None => file.packet_count,
        })
    }

    fn pcm_data_bytes(
        source: &mut BoxedSource,
        hint: Option<u32>,
        codec: AudioCodec,
        open_mode: SourceOpenMode,
    ) -> DecodeResult<Option<u64>> {
        if codec == AudioCodec::Pcm
            && hint == Some(consts::FILE_WAVE_TYPE)
            && open_mode != SourceOpenMode::Complete
        {
            let data = crate::probe::wav_data_range(source)?;
            if let SourceOpenMode::Segmented(end) = open_mode
                && data.end > end
            {
                return Err(DecodeError::InvalidData {
                    detail: "apple.audio_file: WAV data exceeds the declared source extent",
                });
            }
            Ok(Some(data.end - data.start))
        } else {
            Ok(None)
        }
    }

    fn read_buffer_geometry(
        file: &AppleAudioFile,
        asbd: &AudioStreamBasicDescription,
        flac_info: Option<StreamInfo>,
    ) -> DecodeResult<(Option<u32>, usize)> {
        Ok(if asbd.bytes_per_packet == 0 {
            let reported = usize::try_from(file.max_packet_size).map_err(DecodeError::backend)?;
            let flac_bound = flac_info.map_or(0, StreamInfo::max_frame_bytes);
            (None, reported.max(flac_bound).max(4096))
        } else {
            let packets = Self::CBR_BATCH_TARGET_BYTES
                .checked_div(asbd.bytes_per_packet)
                .map_or(1, |packets| packets.max(1));
            let bytes = packets.saturating_mul(asbd.bytes_per_packet);
            (
                Some(packets),
                usize::try_from(bytes).map_err(DecodeError::backend)?,
            )
        })
    }

    fn resolve_asbd(
        file: &AppleAudioFile,
        codec: AudioCodec,
        mut asbd: AudioStreamBasicDescription,
        total_packets: Option<u64>,
    ) -> DecodeResult<ResolvedAsbd> {
        let extra_data = match codec {
            AudioCodec::Pcm => pod_to_vec(&asbd),
            _ => file.magic_cookie().unwrap_or_default(),
        };

        if matches!(
            codec,
            AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2
        ) && !extra_data.is_empty()
        {
            asbd = derive_aac_asbd_from_esds(&extra_data)?;
        }
        let frames_per_packet = if asbd.frames_per_packet > 0 {
            asbd.frames_per_packet
        } else {
            4096
        };

        let flac_info = (codec == AudioCodec::Flac)
            .then(|| StreamInfo::parse(&extra_data).ok())
            .flatten();

        let channels =
            u16::try_from(asbd.channels_per_frame).map_err(|_| DecodeError::InvalidData {
                detail: "apple.audio_file: invalid channel count",
            })?;
        if channels == 0 {
            return Err(DecodeError::InvalidData {
                detail: "apple.audio_file: invalid zero channel count",
            });
        }
        let Some(sample_rate) = sample_rate_from_asbd(asbd.sample_rate) else {
            return Err(DecodeError::InvalidSampleRate {
                resource: "apple.audio_file",
            });
        };
        let spec = checked_audio_spec(
            ChannelLayout::unspecified(channels),
            sample_rate,
            "apple.audio_file",
        )?;
        let flac_duration = flac_info.filter(|info| info.total_samples > 0).map(|info| {
            spec.duration_for(info.total_samples)
                .unwrap_or(Duration::from_nanos(u64::MAX))
        });
        let duration = if codec == AudioCodec::Alac {
            Some(
                spec.duration_for(file.valid_frames()?)
                    .map_err(DecodeError::backend)?,
            )
        } else {
            total_packets
                .filter(|count| *count > 0)
                .map(|total_packets| {
                    let frames = total_packets.saturating_mul(u64::from(frames_per_packet));
                    spec.duration_for(frames)
                        .unwrap_or(Duration::from_nanos(u64::MAX))
                })
                .or(flac_duration)
        };

        Ok(ResolvedAsbd {
            track_info: TrackInfo {
                codec,
                extra_data,
                channels,
                sample_rate,
                packet_tick: Duration::ZERO,
                duration: duration.map(crate::DecoderDuration::RawLength),
                gapless: None,
            },
            asbd,
            flac_info,
            frames_per_packet,
        })
    }

    /// Attach the shared live byte-length handle so a size-less seek can
    /// report an estimated `landed_byte` (see the `byte_len` field).
    pub(crate) fn set_byte_len_handle(&mut self, handle: Option<Arc<AtomicU64>>) {
        self.file.set_byte_len_handle(handle.clone());
        self.byte_len = handle;
    }

    /// Inject encoder priming/padding metadata probed by the factory
    /// layer (for example `iTunSMPB`/`elst` for AAC).
    /// `AudioFileServices` does not expose MP4 edit lists,
    /// so the factory probes the source separately and pipes the
    /// captured trim counts through here.
    pub(crate) const fn set_gapless(&mut self, gapless: Option<crate::gapless::DeclaredGapless>) {
        self.track_info.gapless = gapless;
    }

    /// Whether Apple's standalone file path supports this `(codec,
    /// container)` pair. Used by the factory to gate dispatch into
    /// [`Self::open_for_with_mode`]; mirrors [`Self::file_type_id`].
    #[must_use]
    pub(crate) fn supports(codec: AudioCodec, container: Option<ContainerFormat>) -> bool {
        container.is_some_and(|c| Self::file_type_id(codec, c).is_some())
    }

    const fn validate_codec(codec: AudioCodec, format_id: u32) -> DecodeResult<()> {
        let matches_codec = match codec {
            AudioCodec::Pcm => format_id == consts::FORMAT_LINEAR_PCM,
            AudioCodec::Flac => format_id == consts::FORMAT_FLAC,
            AudioCodec::Alac => format_id == consts::FORMAT_APPLE_LOSSLESS,
            AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => matches!(
                format_id,
                consts::FORMAT_MPEG4_AAC | AUDIO_FORMAT_MPEG4_AAC_HE | AUDIO_FORMAT_MPEG4_AAC_HE_V2
            ),
            _ => false,
        };
        if !matches_codec {
            return Err(DecodeError::InvalidData {
                detail: "apple.audio_file: codec does not match supplied metadata",
            });
        }
        Ok(())
    }
}

impl Demuxer for AppleAudioFileDemuxer {
    fn metadata(&self) -> crate::TrackMetadata {
        self.metadata.clone()
    }

    fn duration(&self) -> Option<crate::DecoderDuration> {
        self.track_info.duration
    }

    fn media_origin(&self) -> Option<Duration> {
        Some(Duration::ZERO)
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
                data: &self.read_buf[..self.last_read_len],
                packet_desc: if self.cbr_batch_packets.is_some() {
                    &[]
                } else {
                    &self.last_packet_desc_blob
                },
            }),
            Some(PreparedPacket::Pending(reason)) => DemuxOutcome::Pending(reason),
            Some(PreparedPacket::Eof) => DemuxOutcome::Eof,
            None => DemuxOutcome::Pending(PendingReason::Retry),
        })
    }

    fn packet_metadata(&mut self) -> Poll<PacketMetadata> {
        let (Some(map), Some(PreparedPacket::Frame { .. } | PreparedPacket::Eof)) =
            (&self.byte_map, &self.prepared)
        else {
            return Poll::Ready(PacketMetadata::default());
        };
        let Some(byte) = self.file.packet_to_byte(self.next_packet.saturating_sub(1)) else {
            return Poll::Ready(PacketMetadata::default());
        };
        map.poll_segment_at_byte(byte)
            .map(|segment| segment.map_or_else(PacketMetadata::default, PacketMetadata::from))
    }

    fn prepare_frame(&mut self) -> DecodeResult<()> {
        if self.prepared.is_none() {
            self.prepared = Some(self.read_frame()?.into());
        }
        Ok(())
    }

    /// Use native packet offsets when available without extending FLAC indexing.
    /// An authoritative source length and track duration can otherwise estimate the seek byte.
    fn seek(&mut self, target: Duration, priming: CodecPriming) -> DecodeResult<DemuxSeekOutcome> {
        self.prepared = None;
        let spec = self.audio_spec()?;
        if let Some(total_packets) = self.total_packets {
            let total_frames = total_packets.saturating_mul(u64::from(self.frames_per_packet));
            let total_duration = spec
                .duration_for(total_frames)
                .unwrap_or(Duration::from_nanos(u64::MAX));
            if target >= total_duration {
                return Ok(DemuxSeekOutcome::PastEof {
                    duration: total_duration,
                });
            }
        }

        if self.total_packets == Some(0) {
            return Ok(DemuxSeekOutcome::PastEof {
                duration: Duration::ZERO,
            });
        }

        let target_frames = spec.frames_for(target).map_or(usize::MAX, FrameCount::get);
        let target_frame = u64::try_from(target_frames).map_err(DecodeError::backend)?;
        let target_packet = target_frame / u64::from(self.frames_per_packet.max(1));
        let backup = u64::from(priming.packets).min(target_packet);
        let landed_packet = target_packet.saturating_sub(backup);
        self.next_packet = landed_packet;

        let landed_frame = landed_packet.saturating_mul(u64::from(self.frames_per_packet));
        let landed_at = spec
            .duration_for(landed_frame)
            .unwrap_or(Duration::from_nanos(u64::MAX));

        let landed_byte = self
            .file
            .packet_to_byte(landed_packet)
            .or_else(|| self.estimate_landed_byte(landed_at));

        Ok(DemuxSeekOutcome::Landed {
            landed_at,
            landed_byte,
            preroll: PrerollHint::NotNeeded,
        })
    }

    fn track_info(&self) -> &TrackInfo {
        &self.track_info
    }
}

struct PacketChunk {
    bytes: u32,
    frames: u64,
    packets: u64,
    has_desc: bool,
}

struct ResolvedAsbd {
    asbd: AudioStreamBasicDescription,
    flac_info: Option<StreamInfo>,
    track_info: TrackInfo,
    frames_per_packet: u32,
}

impl AppleAudioFileDemuxer {
    /// Not-ready data surfaces as `Pending`, never `Err`. An `Err` maps to
    /// `Interrupted` and retries hot instead of parking the worker. The packet
    /// cursor stays unadvanced.
    fn read_frame(&mut self) -> DecodeResult<DemuxOutcome<'_>> {
        if self
            .total_packets
            .is_some_and(|total_packets| self.next_packet >= total_packets)
        {
            return Ok(DemuxOutcome::Eof);
        }

        let spec = self.audio_spec()?;
        let start_packet = self.next_packet;
        let frame_idx = start_packet.saturating_mul(u64::from(self.frames_per_packet));
        let pts = spec
            .duration_for(frame_idx)
            .unwrap_or(Duration::from_nanos(u64::MAX));

        let chunk = match self.read_next_packets(start_packet) {
            Ok(Some(chunk)) => chunk,
            Ok(None) => return Ok(DemuxOutcome::Eof),
            Err(e) => {
                if let Some(reason) = e.pending_reason() {
                    return Ok(DemuxOutcome::Pending(reason));
                }
                return Err(e);
            }
        };

        self.last_read_len = usize::try_from(chunk.bytes).map_err(DecodeError::backend)?;
        let dur = spec
            .duration_for(chunk.frames)
            .unwrap_or(Duration::from_nanos(u64::MAX));
        self.next_packet = start_packet.saturating_add(chunk.packets);
        let packet_desc = if chunk.has_desc {
            self.last_packet_desc_blob.as_slice()
        } else {
            &[]
        };
        Ok(DemuxOutcome::Frame(Frame {
            pts,
            data: &self.read_buf[..self.last_read_len],
            duration: dur,
            packet_desc,
        }))
    }

    fn read_next_packets(&mut self, start_packet: u64) -> DecodeResult<Option<PacketChunk>> {
        if let Some(batch_packets) = self.cbr_batch_packets {
            let want = self
                .total_packets
                .map_or(Ok(batch_packets), |total_packets| {
                    let remaining = total_packets.saturating_sub(start_packet);
                    if remaining >= u64::from(batch_packets) {
                        Ok(batch_packets)
                    } else {
                        u32::try_from(remaining).map_err(DecodeError::backend)
                    }
                })?;
            let (bytes, packets_read) =
                self.file
                    .read_packets_cbr(start_packet, want, &mut self.read_buf)?;
            if packets_read == 0 {
                return Ok(None);
            }
            return Ok(Some(PacketChunk {
                bytes,
                frames: u64::from(packets_read).saturating_mul(u64::from(self.frames_per_packet)),
                packets: u64::from(packets_read),
                has_desc: false,
            }));
        }

        let Some((bytes, desc)) = self.file.read_packet(start_packet, &mut self.read_buf)? else {
            return Ok(None);
        };
        if !pod_write_to_slice(&desc, &mut self.last_packet_desc_blob) {
            return Err(DecodeError::InvalidData {
                detail: "packet descriptor buffer has invalid Apple ABI size",
            });
        }
        let frames = if desc.variable_frames_in_packet > 0 {
            u64::from(desc.variable_frames_in_packet)
        } else {
            u64::from(self.frames_per_packet)
        };
        Ok(Some(PacketChunk {
            bytes,
            frames,
            packets: 1,
            has_desc: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        assert_matches,
        io::{self, Cursor, Error, ErrorKind, Read, Seek, SeekFrom},
        sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        task::Poll,
    };

    use kithara_platform::sync::Arc;
    use kithara_stream::{
        AudioCodec, ContainerFormat, NotReadyCause, PendingReason, SourcePhase, StreamPending,
    };
    use kithara_test_fixtures::{
        assets::signal_profile_flac_flac_96000_2ch_24bit, fixtures::tone_wav,
        unit_fixtures::flac_saw,
    };
    use kithara_test_utils::kithara;

    use super::{AppleAudioFile, AppleAudioFileDemuxer, Duration, SourceOpenMode, consts};
    use crate::{
        codec::CodecPriming,
        demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer},
        fmp4::test_layout::{FakeSegmented, aac_one},
        test_pools,
    };

    #[kithara::test(platform = apple, native)]
    #[case::wave_hint(Some(consts::FILE_WAVE_TYPE))]
    #[case::auto_detect(None)]
    fn unknown_size_non_flac_packet_offsets_remain_unknown(
        #[case] hint: Option<u32>,
        tone_wav: &'static [u8],
        aac_one: (Vec<u8>, FakeSegmented),
    ) {
        let total = u64::try_from(tone_wav.len()).expect("fixture length");
        let source = NotReadySource::unknown_size(tone_wav.to_vec(), total);
        let pools = test_pools::pools();
        let file = AppleAudioFile::open_sized_streaming(Box::new(source), hint, &pools)
            .expect("unknown-size WAV open");
        assert!(file.data_format.bytes_per_frame > 0);
        assert_eq!(file.packet_count, None);
        for packet in [0, 1, 128] {
            assert_eq!(file.packet_to_byte(packet), None, "packet {packet}");
        }
        let mut demuxer = AppleAudioFileDemuxer::open(
            Box::new(NotReadySource::unknown_size(tone_wav.to_vec(), total)),
            hint,
            AudioCodec::Pcm,
            SourceOpenMode::Streaming,
            &pools,
        )
        .expect("unknown-size demuxer");
        demuxer.set_byte_map(Some(Arc::new(aac_one.1)));
        demuxer
            .prepare_frame()
            .expect("prepare unknown-size packet");
        let Poll::Ready((outcome, metadata)) =
            demuxer.next_packet_prepared().expect("unmapped packet")
        else {
            panic!("published packet metadata");
        };
        assert_matches!(outcome, DemuxOutcome::Frame(_));
        assert!(metadata.segment_index.is_none());
    }

    #[kithara::test(platform = apple)]
    fn open_wav_demuxer_track_info_and_first_frame(tone_wav: &'static [u8]) {
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(tone_wav.to_vec())),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Complete,
        )
        .expect("open_for(Pcm, Wav) must succeed");

        let info = dx.track_info();
        assert_eq!(info.codec, AudioCodec::Pcm);
        assert!(info.channels >= 1);
        assert!(info.sample_rate >= 8000);
        assert!(info.duration.is_some());
        let duration = info.duration;

        match dx.next_frame().expect("next_frame ok") {
            DemuxOutcome::Frame(frame) => assert!(!frame.data.is_empty()),
            other => panic!("expected Frame, got {other:?}"),
        }

        let length = u64::try_from(tone_wav.len()).expect("fixture length");
        for mode in [SourceOpenMode::Streaming, SourceOpenMode::Segmented(length)] {
            let tail_read = Arc::new(AtomicBool::new(false));
            let mut streamed = AppleAudioFileDemuxer::open_for_with_mode(
                Box::new(NotReadySource::new(
                    tone_wav.to_vec(),
                    length / 2,
                    Some(Arc::clone(&tail_read)),
                )),
                AudioCodec::Pcm,
                Some(ContainerFormat::Wav),
                mode,
            )
            .expect("WAV header prefix supplies its complete frame count");
            assert_eq!(streamed.track_info().duration, duration, "{mode:?}");
            assert!(
                !tail_read.load(Ordering::Acquire),
                "{mode:?} must resolve PCM extent without reading the unavailable tail"
            );
            assert!(matches!(
                streamed.next_frame().expect("first streamed PCM packet"),
                DemuxOutcome::Frame(frame) if !frame.data.is_empty()
            ));
            assert!(!tail_read.load(Ordering::Acquire));
        }
    }

    /// `supports` is the exact predicate the decoder factory gates
    /// standalone `AudioFileServices` dispatch on.
    /// Native FLAC (`fLaC`, `audio/flac`) is the regression contract. The iOS
    /// build has no Symphonia fallback, so `false` causes `Unsupported codec:
    /// Flac` on every `streamfl` track. fMP4-FLAC and container-less FLAC must
    /// stay `false`; they use the segment-aware path.
    #[kithara::test(platform = apple)]
    #[case(AudioCodec::Pcm, Some(ContainerFormat::Wav), true)]
    #[case(AudioCodec::Mp3, Some(ContainerFormat::MpegAudio), false)]
    #[case(AudioCodec::Flac, Some(ContainerFormat::Flac), true)]
    #[case(AudioCodec::Flac, Some(ContainerFormat::Mp4), true)]
    #[case(AudioCodec::Alac, Some(ContainerFormat::Mp4), true)]
    #[case(AudioCodec::AacLc, Some(ContainerFormat::Mp4), true)]
    #[case(AudioCodec::Flac, Some(ContainerFormat::Fmp4), false)]
    #[case(AudioCodec::Flac, None, false)]
    fn supports_covers_standalone_dispatch_matrix(
        #[case] codec: AudioCodec,
        #[case] container: Option<ContainerFormat>,
        #[case] expected: bool,
    ) {
        assert_eq!(
            AppleAudioFileDemuxer::supports(codec, container),
            expected,
            "supports({codec:?}, {container:?})"
        );
    }

    #[kithara::test(platform = apple)]
    fn standalone_mp4_flac_decodes_to_pcm_via_factory() {
        use std::fs;

        use kithara_stream::MediaInfo;
        use kithara_test_fixtures::hls;

        use crate::{DecoderBackend, DecoderChunkOutcome, DecoderConfig, DecoderFactory};

        let bundle = hls::long_plain();
        let mut mp4_flac = fs::read(
            bundle
                .get("/hls/init-slossless-a1.mp4")
                .expect("FLAC MP4 init")
                .path(),
        )
        .expect("read FLAC MP4 init");
        mp4_flac.extend_from_slice(
            &fs::read(
                bundle
                    .get("/hls/segment-1-slossless-a1.m4s")
                    .expect("FLAC MP4 segment")
                    .path(),
            )
            .expect("read FLAC MP4 segment"),
        );

        let info = MediaInfo::builder()
            .codec(AudioCodec::Flac)
            .container(ContainerFormat::Mp4)
            .build();
        let config: DecoderConfig<kithara_resampler::NoResamplerBackend, test_pools::TestPools> =
            DecoderConfig::builder()
                .backend(DecoderBackend::Apple)
                .pools(test_pools::pools())
                .build();
        let mut decoder =
            DecoderFactory::create_from_media_info(Cursor::new(mp4_flac), &info, config)
                .expect("Apple decoder factory must open standalone MP4-FLAC");

        let mut pcm = Vec::new();
        for _ in 0..8 {
            match decoder.next_chunk().expect("decode MP4-FLAC chunk") {
                DecoderChunkOutcome::Chunk(chunk) => {
                    assert!(chunk.samples.iter().all(|s| s.is_finite()));
                    pcm.extend_from_slice(&chunk.samples);
                    if pcm.len() >= 4096 {
                        break;
                    }
                }
                DecoderChunkOutcome::Pending(_) | DecoderChunkOutcome::Advanced => continue,
                DecoderChunkOutcome::Eof => break,
            }
        }
        assert!(
            pcm.iter().any(|s| s.abs() > 1e-6),
            "standalone MP4-FLAC must decode non-zero PCM, got {} samples",
            pcm.len()
        );
    }

    /// Streamed source: bytes past `ready` are not delivered yet. Mirrors
    /// `Stream::probe_read` - a read at/past the boundary fails with an
    /// `Interrupted` `io::Error` carrying a typed [`StreamPending`] payload.
    struct NotReadySource {
        inner: Cursor<Vec<u8>>,
        notify_not_ready: Option<Arc<AtomicBool>>,
        ready: Arc<AtomicU64>,
        known_size: bool,
    }

    impl NotReadySource {
        fn new(bytes: Vec<u8>, ready: u64, notify_not_ready: Option<Arc<AtomicBool>>) -> Self {
            let inner = Cursor::new(bytes);
            Self {
                inner,
                notify_not_ready,
                ready: Arc::new(AtomicU64::new(ready)),
                known_size: true,
            }
        }

        fn unknown_size(bytes: Vec<u8>, ready: u64) -> Self {
            Self {
                known_size: false,
                ..Self::new(bytes, ready, None)
            }
        }
    }

    impl Read for NotReadySource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let pos = self.inner.position();
            let len = u64::try_from(self.inner.get_ref().len())
                .map_err(|_| Error::other("NotReadySource length exceeds u64"))?;
            let ready = self.ready.load(Ordering::Acquire);
            if ready >= len {
                return self.inner.read(buf);
            }
            let want = u64::try_from(buf.len())
                .map_err(|_| Error::other("NotReadySource request exceeds u64"))?;
            // `probe_read` waits on the whole requested range; a request crossing
            // the delivery boundary fails instead of returning a partial read.
            if pos.saturating_add(want) > ready {
                if let Some(notify_not_ready) = &self.notify_not_ready {
                    notify_not_ready.store(true, Ordering::Release);
                }
                return Err(not_ready_error(pos, buf.len(), Some(len)));
            }
            self.inner.read(buf)
        }
    }

    impl Seek for NotReadySource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if !self.known_size && matches!(pos, SeekFrom::End(_)) {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "unknown streaming extent",
                ));
            }
            self.inner.seek(pos)
        }
    }

    fn not_ready_error(pos: u64, want: usize, len: Option<u64>) -> Error {
        Error::new(
            ErrorKind::Interrupted,
            StreamPending::new(
                PendingReason::NotReady(NotReadyCause::WaitBudgetExhausted),
                pos,
                want,
                len,
                SourcePhase::Waiting,
            ),
        )
    }

    struct PrefixReadySource {
        inner: Cursor<Vec<u8>>,
        ready: Arc<AtomicU64>,
        known_size: bool,
    }

    impl PrefixReadySource {
        fn new(bytes: Vec<u8>, ready: u64, known_size: bool) -> Self {
            Self {
                inner: Cursor::new(bytes),
                ready: Arc::new(AtomicU64::new(ready)),
                known_size,
            }
        }
    }

    impl Read for PrefixReadySource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let pos = self.inner.position();
            let len = u64::try_from(self.inner.get_ref().len())
                .map_err(|_| Error::other("PrefixReadySource length exceeds u64"))?;
            let ready = self.ready.load(Ordering::Acquire).min(len);
            if pos < ready {
                let available = usize::try_from(ready - pos)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                return self.inner.read(&mut buf[..available]);
            }
            if ready >= len {
                return Ok(0);
            }
            Err(not_ready_error(
                pos,
                buf.len(),
                self.known_size.then_some(len),
            ))
        }
    }

    impl Seek for PrefixReadySource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            if !self.known_size && matches!(pos, SeekFrom::End(_)) {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "unknown streaming extent",
                ));
            }
            self.inner.seek(pos)
        }
    }

    #[kithara::test(platform = apple, native)]
    #[case::known_size(true)]
    #[case::unknown_size(false)]
    fn streaming_wav_partial_prefix_read_parks_instead_of_false_eof(
        #[case] known_size: bool,
        tone_wav: &'static [u8],
    ) {
        let mut complete = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(tone_wav.to_vec())),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Complete,
        )
        .expect("complete reference WAV open");
        let mut expected_pcm = Vec::new();
        loop {
            match complete.next_frame().expect("reference WAV packet") {
                DemuxOutcome::Frame(frame) => expected_pcm.extend_from_slice(frame.data),
                DemuxOutcome::Eof => break,
                outcome @ DemuxOutcome::Pending(_) => {
                    panic!("complete reference WAV must not suspend: {outcome:?}")
                }
            }
        }

        let bytes = tone_wav.to_vec();
        let total = u64::try_from(bytes.len()).expect("fixture length fits in u64");
        let initial_ready = 44 + 4036 * 4 + 2;
        assert!(total > initial_ready);

        let source = PrefixReadySource::new(bytes, initial_ready, known_size);
        let ready = Arc::clone(&source.ready);
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(source),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Streaming,
        )
        .expect("streaming WAV open");

        let steps = [1_u64, 2, 3, 5, 1000, 16_383];
        let mut step_index = 0_usize;
        let mut actual_pcm = Vec::new();
        let mut pending_seen = false;
        let mut last_pts = None;
        let mut polls = 0_usize;
        loop {
            polls += 1;
            assert!(polls < 20_000, "streamed WAV demuxer failed to progress");
            match dx.next_frame().expect("streamed WAV outcome") {
                DemuxOutcome::Frame(frame) => {
                    assert!(!frame.data.is_empty());
                    if let Some(prev) = last_pts {
                        assert!(frame.pts >= prev);
                    }
                    last_pts = Some(frame.pts);
                    actual_pcm.extend_from_slice(frame.data);
                }
                DemuxOutcome::Pending(PendingReason::NotReady(_)) => {
                    let current = ready.load(Ordering::Acquire);
                    assert!(
                        current < total,
                        "streamed WAV must not report NotReady after full fixture delivery"
                    );
                    let step = steps[step_index % steps.len()];
                    step_index += 1;
                    ready.store(current.saturating_add(step).min(total), Ordering::Release);
                    pending_seen = true;
                }
                DemuxOutcome::Eof => {
                    assert!(
                        pending_seen,
                        "fixture must observe NotReady across the initial prefix"
                    );
                    assert_eq!(
                        ready.load(Ordering::Acquire),
                        total,
                        "partial prefix returned false natural EOF before remaining bytes landed"
                    );
                    break;
                }
                other @ DemuxOutcome::Pending(_) => {
                    panic!("unexpected streamed WAV outcome: {other:?}")
                }
            }
        }
        assert_eq!(actual_pcm, expected_pcm);
    }

    /// Contract pin (#110): "data not ready" must return
    /// `DemuxOutcome::Pending`, never `Err`. The decode loop classifies `Err`
    /// as `Interrupted` and retries right away. That hot spin burns a core
    /// instead of parking the worker.
    #[kithara::test(platform = apple)]
    fn next_frame_surfaces_not_ready_as_pending_not_err(tone_wav: &'static [u8]) {
        let bytes = tone_wav.to_vec();
        let ready = u64::try_from(bytes.len() / 2).expect("fixture length fits in u64");
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(NotReadySource::new(bytes, ready, None)),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Complete,
        )
        .expect("open_for must succeed with the header prefix available");

        loop {
            match dx.next_frame() {
                Ok(DemuxOutcome::Frame(_)) => {}
                Ok(DemuxOutcome::Pending(PendingReason::NotReady(_))) => return,
                Ok(other) => panic!("unexpected outcome before the not-ready boundary: {other:?}"),
                Err(e) => panic!("data-not-ready must surface as Pending, got Err: {e}"),
            }
        }
    }

    /// Regression (#device-flac-slow-load): a streamed FLAC must open
    /// without `AudioFileServices` scanning the whole file to build a packet
    /// table (the `packet_count()` query a complete open issues). The scan
    /// reads to EOF - 3-37 s of startup latency on device and a full
    /// download wait on a streamed source.
    #[kithara::test(platform = apple)]
    fn open_flac_demuxer_does_not_require_tail_bytes(flac_saw: &'static [u8]) {
        let bytes = flac_saw.to_vec();
        // A bounded streaming open reads the header + first frame (~27 KiB)
        // regardless of file size; this prefix covers that.
        let ready = 64_u64 * 1024;
        assert!(
            u64::try_from(bytes.len()).is_ok_and(|len| len > ready),
            "the fixture must outlast the ready prefix, or a full-file scan \
             would not cross it and this test would pass for nothing",
        );
        let tail_read_attempted = Arc::new(AtomicBool::new(false));
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(NotReadySource::new(
                bytes,
                ready,
                Some(Arc::clone(&tail_read_attempted)),
            )),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("FLAC streaming open must not require tail bytes");
        assert!(
            !tail_read_attempted.load(Ordering::Acquire),
            "FLAC streaming open must not scan past the startup prefix"
        );

        match dx
            .next_frame()
            .expect("first FLAC frame read returns a status")
        {
            DemuxOutcome::Frame(frame) => assert!(!frame.data.is_empty()),
            DemuxOutcome::Pending(PendingReason::NotReady(_)) => {}
            other => panic!("unexpected first FLAC outcome: {other:?}"),
        }
    }

    /// Streaming FLAC regression (#device-flac-stall). When a read crosses the
    /// undownloaded boundary, return `Pending` so the worker parks for more
    /// data. `AudioFileServices` hides the read-callback failure as EOF (noErr,
    /// 0 packets) for FLAC. Before the fix, tracks ended mid-stream and needed
    /// manual play kicks. The fix combines a sized streaming open with
    /// `read_packet` checking the stashed error.
    #[kithara::test(platform = apple)]
    fn flac_streaming_not_ready_surfaces_pending_not_eof(flac_saw: &'static [u8]) {
        let bytes = flac_saw.to_vec();
        // Header + several frames are ready; the rest is "not downloaded".
        let ready = 64_u64 * 1024;
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(NotReadySource::new(bytes, ready, None)),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("streaming FLAC open");

        let mut produced = 0usize;
        loop {
            match dx.next_frame() {
                Ok(DemuxOutcome::Frame(_)) => {
                    produced += 1;
                    assert!(
                        produced < 5000,
                        "drained the whole fixture without reaching the not-ready boundary"
                    );
                }
                Ok(DemuxOutcome::Pending(PendingReason::NotReady(_))) => break,
                Ok(DemuxOutcome::Eof) => panic!(
                    "not-ready boundary surfaced as EOF after {produced} frames — \
                     the track would end mid-stream"
                ),
                other => panic!("unexpected outcome at the not-ready boundary: {other:?}"),
            }
        }
        assert!(
            produced > 0,
            "should decode the ready prefix before parking"
        );
    }

    #[kithara::test(platform = apple, native)]
    #[case::streaming(SourceOpenMode::Streaming)]
    #[case::complete(SourceOpenMode::Complete)]
    fn unknown_size_flac_produces_another_packet_as_the_resource_grows(
        #[case] open_mode: SourceOpenMode,
        flac_saw: &'static [u8],
    ) {
        let bytes = flac_saw.to_vec();
        let total = u64::try_from(bytes.len()).expect("fixture length fits in u64");
        assert!(total > 64 * 1024, "fixture must exceed its ready prefix");
        let mut complete = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(flac_saw)),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Complete,
        )
        .expect("complete reference FLAC open");
        let source = NotReadySource::unknown_size(bytes, 64 * 1024);
        let ready = Arc::clone(&source.ready);
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(source),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            open_mode,
        )
        .expect("unknown-size FLAC open");

        let mut produced = 0_usize;
        let mut pending_seen = false;
        loop {
            match dx.next_frame() {
                Ok(DemuxOutcome::Frame(frame)) => {
                    assert!(!frame.data.is_empty());
                    let expected = complete.next_frame().expect("complete reference packet");
                    let DemuxOutcome::Frame(expected) = expected else {
                        panic!("growing FLAC must match the complete file, got {expected:?}");
                    };
                    assert_eq!(frame.pts, expected.pts);
                    assert_eq!(frame.duration, expected.duration);
                    assert_eq!(frame.data, expected.data);
                    produced += 1;
                    assert!(produced < 5000, "fixture never reached its ready frontier");
                }
                Ok(DemuxOutcome::Pending(PendingReason::NotReady(_))) => {
                    let current = ready.load(Ordering::Acquire);
                    let next = current.saturating_add(4096).min(total);
                    assert!(next > current, "fixture must not park at its real EOF");
                    pending_seen = true;
                    ready.store(next, Ordering::Release);
                }
                Ok(DemuxOutcome::Eof) => {
                    assert!(pending_seen, "fixture must exercise a partial resource");
                    assert_eq!(
                        ready.load(Ordering::Acquire),
                        total,
                        "growing FLAC ended after {produced} packets"
                    );
                    assert!(matches!(
                        complete.next_frame().expect("complete reference EOF"),
                        DemuxOutcome::Eof
                    ));
                    assert!(matches!(
                        dx.next_frame().expect("stable growing FLAC EOF"),
                        DemuxOutcome::Eof
                    ));
                    return;
                }
                Ok(other) => panic!("unexpected growing FLAC outcome: {other:?}"),
                Err(error) => panic!(
                    "growing FLAC failed after {produced} packets at byte {}/{total}: {error}",
                    ready.load(Ordering::Acquire)
                ),
            }
        }
    }

    #[kithara::test(platform = apple, native)]
    #[case::known_size(true)]
    #[case::unknown_size(false)]
    fn flac_seek_into_a_waiting_packet_resumes_when_bytes_arrive(#[case] known_size: bool) {
        let bytes = signal_profile_flac_flac_96000_2ch_24bit().bytes().to_vec();
        let total = u64::try_from(bytes.len()).expect("fixture length fits in u64");
        let prefix = 96 * 1024;
        assert!(total > prefix, "the fixture must exceed its ready prefix");
        let boundary = Arc::new(AtomicBool::new(false));
        let mut source = if known_size {
            NotReadySource::new(bytes, prefix, None)
        } else {
            NotReadySource::unknown_size(bytes, prefix)
        };
        source.notify_not_ready = Some(Arc::clone(&boundary));
        let ready = Arc::clone(&source.ready);
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(source),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("streaming FLAC open");
        assert_eq!(dx.track_info().sample_rate, 96_000);
        assert_eq!(dx.track_info().channels, 2);
        assert_eq!(
            dx.duration(),
            Some(crate::DecoderDuration::RawLength(Duration::from_secs(6)))
        );

        let target = Duration::from_secs(1);
        for index in 0..4 {
            let outcome = dx.next_frame().expect("ready startup frame");
            let DemuxOutcome::Frame(frame) = outcome else {
                panic!("startup frame {index} must be ready, got {outcome:?}");
            };
            assert!(frame.pts + frame.duration < target);
        }
        assert!(
            !boundary.load(Ordering::Acquire),
            "startup reads must stay inside the ready prefix"
        );

        let seek = dx
            .seek(target, CodecPriming::default())
            .expect("seek before target delivery");
        assert!(matches!(
            seek,
            DemuxSeekOutcome::Landed {
                landed_byte: None,
                ..
            }
        ));
        assert!(
            !boundary.load(Ordering::Acquire),
            "seek translation must not index unavailable bytes"
        );
        let outcome = dx.next_frame().expect("target frame status");
        assert!(
            matches!(outcome, DemuxOutcome::Pending(PendingReason::NotReady(_))),
            "the unavailable target must stay pending, got {outcome:?}"
        );
        assert!(
            boundary.load(Ordering::Acquire),
            "the target read must reach the unavailable bytes"
        );

        ready.store(total, Ordering::Release);
        let outcome = dx.next_frame().expect("released target frame");
        let DemuxOutcome::Frame(frame) = outcome else {
            panic!("the same decoder must resume after its bytes arrive, got {outcome:?}");
        };
        assert!(!frame.data.is_empty());
        assert!(frame.pts <= target && frame.pts + frame.duration > target);
    }

    #[kithara::test(platform = apple, native)]
    #[case::known_size(true)]
    #[case::unknown_size(false)]
    fn indexed_flac_packet_resumes_when_its_bytes_are_unavailable(#[case] known_size: bool) {
        let bytes = signal_profile_flac_flac_96000_2ch_24bit().bytes().to_vec();
        let total = u64::try_from(bytes.len()).expect("fixture length fits in u64");
        let source = if known_size {
            NotReadySource::new(bytes, total, None)
        } else {
            NotReadySource::unknown_size(bytes, total)
        };
        let ready = Arc::clone(&source.ready);
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(source),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("streaming FLAC open");
        let indexed_through = Duration::from_secs(2);
        loop {
            let outcome = dx.next_frame().expect("available FLAC packet");
            let DemuxOutcome::Frame(frame) = outcome else {
                panic!("the fully available prefix must produce a packet, got {outcome:?}");
            };
            if frame.pts >= indexed_through {
                break;
            }
        }
        let target = Duration::from_secs(1);
        assert!(matches!(
            dx.seek(target, CodecPriming::default())
                .expect("seek to an indexed packet"),
            DemuxSeekOutcome::Landed {
                landed_byte: Some(_),
                ..
            }
        ));
        ready.store(64 * 1024, Ordering::Release);
        let outcome = dx.next_frame().expect("unavailable indexed packet status");
        assert!(
            matches!(outcome, DemuxOutcome::Pending(PendingReason::NotReady(_))),
            "an indexed packet with unavailable bytes must stay pending, got {outcome:?}"
        );
        ready.store(total, Ordering::Release);
        let outcome = dx.next_frame().expect("released indexed packet");
        let DemuxOutcome::Frame(frame) = outcome else {
            panic!("the same native index must resume its packet, got {outcome:?}");
        };
        assert!(!frame.data.is_empty());
        assert!(frame.pts <= target && frame.pts + frame.duration > target);
    }

    #[kithara::test(platform = apple, native)]
    #[case::known_size(true)]
    #[case::unknown_size(false)]
    fn streaming_flac_walk_and_indexed_seeks_preserve_every_packet(#[case] known_size: bool) {
        let bytes = signal_profile_flac_flac_96000_2ch_24bit().bytes().to_vec();
        let total = u64::try_from(bytes.len()).expect("fixture length fits in u64");
        let mut complete = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(bytes.clone())),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Complete,
        )
        .expect("complete FLAC open");
        let source = if known_size {
            NotReadySource::new(bytes, total, None)
        } else {
            NotReadySource::unknown_size(bytes, total)
        };
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(source),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("streaming FLAC open");
        let mut packets = Vec::new();
        loop {
            match dx.next_frame().expect("fully available native packet") {
                DemuxOutcome::Frame(frame) => {
                    assert!(!frame.data.is_empty());
                    let expected = complete.next_frame().expect("complete reference packet");
                    let DemuxOutcome::Frame(expected) = expected else {
                        panic!("streaming read must match the complete file, got {expected:?}");
                    };
                    assert_eq!(frame.pts, expected.pts);
                    assert_eq!(frame.duration, expected.duration);
                    assert_eq!(
                        frame.data.len(),
                        expected.data.len(),
                        "native packet length at {:?}",
                        frame.pts
                    );
                    assert_eq!(frame.data, expected.data);
                    assert!(
                        packets.len() < 200,
                        "native walk must reach the fixture EOF"
                    );
                    packets.push((frame.pts, frame.duration, frame.data.to_vec()));
                }
                DemuxOutcome::Eof => break,
                outcome @ DemuxOutcome::Pending(_) => {
                    panic!("available data must produce a packet or EOF, got {outcome:?}")
                }
            }
        }
        assert!(matches!(
            complete.next_frame().expect("complete reference EOF"),
            DemuxOutcome::Eof
        ));
        let (last_pts, last_duration, _) = packets.last().expect("fixture packets");
        let duration = Duration::from_secs(6);
        assert_eq!(
            dx.duration(),
            Some(crate::DecoderDuration::RawLength(duration))
        );
        assert!(*last_pts < duration && *last_pts + *last_duration >= duration);
        assert!(matches!(
            dx.next_frame().expect("stable natural EOF"),
            DemuxOutcome::Eof
        ));
        for seconds in [1, 4, 0, 5, 2] {
            let target = Duration::from_secs(seconds);
            let expected = packets
                .iter()
                .find(|(pts, duration, _)| *pts <= target && *pts + *duration > target)
                .expect("indexed target packet");
            assert!(matches!(
                dx.seek(target, CodecPriming::default())
                    .expect("seek inside the complete index"),
                DemuxSeekOutcome::Landed {
                    landed_byte: Some(_),
                    ..
                }
            ));
            let outcome = dx.next_frame().expect("read indexed packet");
            let DemuxOutcome::Frame(actual) = outcome else {
                panic!("indexed target must produce its packet, got {outcome:?}");
            };
            assert_eq!(actual.pts, expected.0);
            assert_eq!(actual.duration, expected.1);
            assert_eq!(actual.data, expected.2);
        }
    }

    /// Streaming source that counts `seek(End)` calls - one per `get_size`
    /// re-query - to pin the size-query cost.`seek(End)` returns the full,
    /// fixed file length (the realistic case where `Content-Length` is known
    /// at open), so a correct decoder needs the size exactly once.
    struct CountingSource {
        calls: Arc<AtomicUsize>,
        end_seeks: Arc<AtomicUsize>,
        inner: Cursor<Vec<u8>>,
    }

    impl Read for CountingSource {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.inner.read(buf)
        }
    }

    impl Seek for CountingSource {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if matches!(pos, SeekFrom::End(_)) {
                self.end_seeks.fetch_add(1, Ordering::Release);
            }
            self.inner.seek(pos)
        }
    }

    #[kithara::test(platform = apple)]
    fn prepared_apple_packet_consumption_does_not_touch_source(tone_wav: &'static [u8]) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut prepared = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(CountingSource {
                inner: Cursor::new(tone_wav.to_vec()),
                end_seeks: Arc::default(),
                calls: Arc::clone(&calls),
            }),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Complete,
        )
        .expect("open prepared WAV");
        let mut direct = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(Cursor::new(tone_wav.to_vec())),
            AudioCodec::Pcm,
            Some(ContainerFormat::Wav),
            SourceOpenMode::Complete,
        )
        .expect("open reference WAV");
        for target in [Duration::ZERO, Duration::from_secs(1), Duration::ZERO] {
            prepared
                .seek(target, CodecPriming::default())
                .expect("seek prepared");
            direct
                .seek(target, CodecPriming::default())
                .expect("seek reference");
            prepared.prepare_frame().expect("prepare packet");
            let before = calls.load(Ordering::Relaxed);
            prepared.prepare_frame().expect("preparation is idempotent");
            let DemuxOutcome::Frame(actual) =
                prepared.next_frame_prepared().expect("consume packet")
            else {
                panic!("expected prepared packet");
            };
            let DemuxOutcome::Frame(expected) = direct.next_frame().expect("reference packet")
            else {
                panic!("expected reference packet");
            };
            assert_eq!(actual.data, expected.data);
            assert_eq!(actual.pts, expected.pts);
            assert_eq!(actual.duration, expected.duration);
            assert_eq!(calls.load(Ordering::Relaxed), before);
        }
    }

    /// Perf contract (#device-flac-stall): streamed-FLAC size queries must be
    /// BOUNDED, not per packet. The first fix re-read source length on every
    /// `get_size`, which `AudioFileServices` calls near every packet. On
    /// device, each `seek(End)` ran per packet and pushed `step_track` to
    /// 10-77 ms, starving the audio worker. With full length known at open,
    /// size lookup must stay O(1).
    #[kithara::test(platform = apple)]
    fn flac_streaming_size_query_is_bounded(flac_saw: &'static [u8]) {
        let bytes = flac_saw.to_vec();
        let end_seeks = Arc::new(AtomicUsize::new(0));
        let mut dx = AppleAudioFileDemuxer::open_for_with_mode(
            Box::new(CountingSource {
                inner: Cursor::new(bytes),
                end_seeks: Arc::clone(&end_seeks),
                calls: Arc::default(),
            }),
            AudioCodec::Flac,
            Some(ContainerFormat::Flac),
            SourceOpenMode::Streaming,
        )
        .expect("streaming FLAC open");

        let mut frames = 0usize;
        loop {
            match dx.next_frame() {
                Ok(DemuxOutcome::Frame(_)) => {
                    frames += 1;
                    assert!(frames < 100_000, "runaway decode");
                }
                Ok(DemuxOutcome::Eof) => break,
                Ok(DemuxOutcome::Pending(reason)) => {
                    panic!("fully-readable source must never surface Pending: {reason:?}")
                }
                Err(e) => panic!("decode error: {e}"),
            }
        }

        let count = end_seeks.load(Ordering::Acquire);
        assert!(
            count <= 4,
            "size query not bounded: {count} seek(End) calls over {frames} frames — \
             get_size must not re-read the source length per packet (the device perf \
             regression that starved step_track). Expected O(1)."
        );
    }
}
