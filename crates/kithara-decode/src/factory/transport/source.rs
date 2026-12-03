use std::{
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::Ordering,
};

use kithara_platform::sync::Arc;
use kithara_stream::{ByteMap, SegmentDescriptor};
use mpeg2ts_reader::{demultiplex::Demultiplex, packet::Packet};
use symphonia_core::io::MediaSource;

use super::demux::Context;
use crate::{DecodeError, DecodeResult, symphonia::adapter::ReadSeekAdapter, traits::BoxedSource};

mod consts {
    pub(super) const MAX_CONFIGURATION_PACKETS: usize = 4_096;
}

/// Extracts the selected program's ADTS bytes while retaining TS input coordinates.
/// The ADTS reader owns access-unit framing and runs on the existing parser worker.
pub(super) struct TransportAudio {
    source: ReadSeekAdapter<BoxedSource>,
    layout: Option<Arc<dyn ByteMap>>,
    segment: Option<SegmentDescriptor>,
    demux: Demultiplex<Context>,
    context: Context,
    packet: [u8; Packet::SIZE],
    filled: usize,
    consumed: usize,
    position: u64,
}

impl TransportAudio {
    pub(super) fn new(
        source: ReadSeekAdapter<BoxedSource>,
        layout: Option<Arc<dyn ByteMap>>,
    ) -> Self {
        let mut context = Context::default();
        let demux = Demultiplex::new(&mut context);
        Self {
            source,
            layout,
            segment: None,
            demux,
            context,
            packet: [0; Packet::SIZE],
            filled: 0,
            consumed: 0,
            position: 0,
        }
    }

    fn fill(&mut self) -> io::Result<bool> {
        self.context
            .payload
            .copy_within(self.consumed..self.context.payload_len, 0);
        self.context.payload_len -= self.consumed;
        self.consumed = 0;
        while self.filled < self.packet.len() {
            let count = self
                .source
                .read(&mut self.packet[self.filled..])
                .map_err(|error| {
                    // ADTS treats UnexpectedEof as EOS; a failed TS read must remain an error.
                    if error.kind() == io::ErrorKind::UnexpectedEof {
                        io::Error::new(io::ErrorKind::InvalidData, error)
                    } else {
                        error
                    }
                })?;
            if count == 0 {
                return if self.filled == 0 {
                    Ok(false)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "truncated MPEG-TS packet",
                    ))
                };
            }
            self.filled += count;
        }
        let adaptation = (self.packet[3] >> 4) & 3;
        let adaptation_end = 5 + usize::from(self.packet[4]);
        if self.packet[0] != 0x47
            || self.packet[1] & 0x80 != 0
            || self.packet[3] & 0xc0 != 0
            || adaptation == 0
            || (adaptation == 2 && adaptation_end > self.packet.len())
            || (adaptation == 3 && adaptation_end >= self.packet.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MPEG-TS packet",
            ));
        }
        self.enter_segment()?;
        self.demux.push(&mut self.context, &self.packet);
        self.filled = 0;
        if let Some(error) = self.context.error.take() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
        Ok(true)
    }

    fn enter_segment(&mut self) -> io::Result<()> {
        let Some(layout) = &self.layout else {
            return Ok(());
        };
        let end = self.source.byte_pos_handle().load(Ordering::Acquire);
        let start = end.checked_sub(Packet::SIZE as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MPEG-TS source position",
            )
        })?;
        if let Some(segment) = &self.segment
            && segment.byte_range.contains(&start)
        {
            return if end <= segment.byte_range.end {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MPEG-TS packet crosses a segment boundary",
                ))
            };
        }
        let segment = layout
            .segment_at_byte(start)
            .filter(|segment| end <= segment.byte_range.end)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MPEG-TS packet has no source segment",
                )
            })?;
        if self.segment.is_some() {
            // PES continuity belongs to one TS segment; ADTS framing spans the byte stream.
            self.context.reset_program();
            self.demux = Demultiplex::new(&mut self.context);
        }
        self.segment = Some(segment);
        Ok(())
    }

    pub(super) fn configuration(&mut self) -> DecodeResult<[u8; 2]> {
        let mut packets = 0;
        while self.context.payload_len < 7 {
            if packets == consts::MAX_CONFIGURATION_PACKETS || !self.fill()? {
                return Err(DecodeError::InvalidData {
                    detail: "MPEG-TS input has no complete AAC configuration",
                });
            }
            packets += 1;
        }
        let header =
            self.context.payload[..7]
                .try_into()
                .map_err(|_| DecodeError::InvalidData {
                    detail: "incomplete MPEG-TS AAC header",
                })?;
        super::super::probe::audio_specific_config(header)
    }
}

impl Read for TransportAudio {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        if target.is_empty() {
            return Ok(0);
        }
        while self.consumed == self.context.payload_len {
            if !self.fill()? {
                return Ok(0);
            }
        }
        let payload = &self.context.payload[self.consumed..self.context.payload_len];
        let count = target.len().min(payload.len());
        target[..count].copy_from_slice(&payload[..count]);
        self.consumed += count;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for TransportAudio {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        match target {
            SeekFrom::Current(0) => Ok(self.position),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "MPEG-TS audio input is forward-only",
            )),
        }
    }
}

impl MediaSource for TransportAudio {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};

    use kithara_test_fixtures::assets::{signal_aac_saw_1s, signal_mpegts_aac_saw_1s};
    use kithara_test_utils::kithara;
    use symphonia_core::{
        formats::{FormatOptions, FormatReader},
        io::{MediaSourceStream, MediaSourceStreamOptions},
    };

    use super::TransportAudio;
    use crate::{symphonia::adapter::ReadSeekAdapter, traits::BoxedSource};

    fn transport(source: BoxedSource) -> TransportAudio {
        TransportAudio::new(ReadSeekAdapter::new(source, None, false), None)
    }

    struct BrokenEnd(Cursor<Vec<u8>>);

    impl Read for BrokenEnd {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            let count = self.0.read(target)?;
            if count == 0 && !target.is_empty() {
                Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "injected transport end",
                ))
            } else {
                Ok(count)
            }
        }
    }

    impl Seek for BrokenEnd {
        fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
            self.0.seek(target)
        }
    }

    fn access_units(bytes: Vec<u8>) -> Vec<Vec<u8>> {
        let stream = MediaSourceStream::new(
            Box::new(Cursor::new(bytes)),
            MediaSourceStreamOptions::default(),
        );
        let mut reader = symphonia_codec_aac::AdtsReader::try_new(stream, FormatOptions::default())
            .expect("ADTS reader");
        let mut units = Vec::new();
        while let Some(packet) = reader.next_packet().expect("AAC access unit") {
            units.push(packet.data.to_vec());
        }
        units
    }

    #[kithara::test(native, flash(false))]
    #[case::one_byte(1)]
    #[case::small_reads(17)]
    #[case::large_reads(4096)]
    fn transport_reads_preserve_every_encoded_access_unit(#[case] read_size: usize) {
        let bytes = signal_mpegts_aac_saw_1s().bytes().to_vec();
        let mut reader = transport(Box::new(Cursor::new(bytes)));
        assert_eq!(
            reader.configuration().expect("AAC configuration"),
            [0x12, 0x10]
        );
        let mut output = Vec::new();
        let mut buffer = vec![0; read_size];
        loop {
            let count = reader.read(&mut buffer).expect("transport payload");
            if count == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..count]);
        }
        assert_eq!(
            access_units(output),
            access_units(signal_aac_saw_1s().bytes().to_vec()),
            "independent FFmpeg remux retains every original AAC access unit"
        );
    }

    #[kithara::test(native, flash(false))]
    #[case::bad_sync(0, 0)]
    #[case::transport_error(1, 0x80)]
    #[case::scrambled(3, 0xc0)]
    #[case::reserved_adaptation(3, 0)]
    fn malformed_transport_packets_are_errors(#[case] index: usize, #[case] byte: u8) {
        let mut bytes = signal_mpegts_aac_saw_1s().bytes().to_vec();
        bytes[index] = byte;
        let mut reader = transport(Box::new(Cursor::new(bytes)));
        let error = reader
            .read(&mut [0; 1])
            .expect_err("invalid transport packet");
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[kithara::test(native, flash(false))]
    fn continuity_errors_without_a_declared_segment_boundary_are_terminal() {
        let asset = signal_mpegts_aac_saw_1s();
        let mut bytes = asset.bytes().to_vec();
        bytes.extend_from_slice(asset.bytes());
        let mut reader = transport(Box::new(Cursor::new(bytes)));
        let error = reader
            .read_to_end(&mut Vec::new())
            .expect_err("unannounced continuity reset");
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "MPEG-TS audio continuity counter changed unexpectedly"
        );
    }

    #[kithara::test(native, flash(false))]
    fn a_partial_transport_packet_is_not_a_clean_end() {
        let bytes = signal_mpegts_aac_saw_1s().bytes()[..187].to_vec();
        let mut reader = transport(Box::new(Cursor::new(bytes)));
        let error = reader
            .read(&mut [0; 1])
            .expect_err("partial transport packet");
        assert_eq!(error.kind(), ErrorKind::InvalidData);
    }

    #[kithara::test(native, flash(false))]
    fn an_input_error_at_a_packet_boundary_is_not_end_of_stream() {
        let bytes = signal_mpegts_aac_saw_1s().bytes().to_vec();
        let mut reader = transport(Box::new(BrokenEnd(Cursor::new(bytes))));
        let error = reader
            .read_to_end(&mut Vec::new())
            .expect_err("failed input");
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("injected transport end"));
    }
}
