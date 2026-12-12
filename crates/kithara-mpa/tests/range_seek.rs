use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    ops::Range,
    sync::{Arc, Mutex},
};

use kithara_mpa::MpaReader;
use kithara_test_utils::kithara;
use symphonia_core::{
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
    units::Timestamp,
};

struct SparseSource {
    cursor: Cursor<Vec<u8>>,
    available: Arc<Mutex<Range<u64>>>,
    seeks: Arc<Mutex<Vec<u64>>>,
    transient: io::ErrorKind,
}

impl Read for SparseSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let allowed = self.available.lock().expect("availability").clone();
        let pos = self.cursor.position();
        if !allowed.contains(&pos) && pos < self.byte_len().expect("length") {
            return Err(self.transient.into());
        }
        let count = buf.len().min(
            usize::try_from(allowed.end.saturating_sub(pos)).expect("available bytes fit usize"),
        );
        self.cursor.read(&mut buf[..count])
    }
}

impl Seek for SparseSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let pos = self.cursor.seek(pos)?;
        self.seeks.lock().expect("seek log").push(pos);
        Ok(pos)
    }
}

impl MediaSource for SparseSource {
    fn byte_len(&self) -> Option<u64> {
        Some(self.cursor.get_ref().len() as u64)
    }

    fn is_seekable(&self) -> bool {
        true
    }
}

struct UnknownLenSource {
    cursor: Cursor<Vec<u8>>,
}

impl Read for UnknownLenSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.cursor.read(buf)
    }
}

impl Seek for UnknownLenSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(pos)
    }
}

impl MediaSource for UnknownLenSource {
    fn byte_len(&self) -> Option<u64> {
        None
    }

    fn is_seekable(&self) -> bool {
        true
    }
}

fn frame(index: u8) -> Vec<u8> {
    let size = match index {
        1 => 104,
        9 => 417,
        14 => 1044,
        _ => unreachable!("fixture bitrate"),
    };
    let mut frame = vec![0; size];
    frame[..3].copy_from_slice(&[0xff, 0xfb, index << 4]);
    frame
}

#[kithara::test]
#[case::headerless(false)]
#[case::info(true)]
fn coarse_timestamps_name_the_landed_padded_constant_bitrate_frame(#[case] tagged: bool) {
    let frames: Vec<_> = (0_u32..1000)
        .map(|index| {
            let mut frame = frame(9);
            if index % 2 == 1 {
                frame[2] |= 2;
                frame.push(0);
            }
            let end = frame.len();
            frame[end - 4..].copy_from_slice(&index.to_be_bytes());
            frame
        })
        .collect();
    let mut bytes = frames.concat();
    if tagged {
        let mut info = frame(9);
        let total = info.len() + bytes.len();
        info[36..40].copy_from_slice(b"Info");
        info[40..44].copy_from_slice(&7_u32.to_be_bytes());
        info[44..48].copy_from_slice(&1000_u32.to_be_bytes());
        info[48..52].copy_from_slice(
            &u32::try_from(total)
                .expect("byte length fits u32")
                .to_be_bytes(),
        );
        for index in 0..100 {
            let offset = info.len() + frames[..index * 10].iter().map(Vec::len).sum::<usize>();
            info[52 + index] = u8::try_from(256 * offset / total).expect("TOC fraction fits u8");
        }
        info.extend(bytes);
        bytes = info;
    }
    let mut reader = MpaReader::try_new(
        MediaSourceStream::new(
            Box::new(Cursor::new(bytes)),
            MediaSourceStreamOptions::default(),
        ),
        FormatOptions::default(),
    )
    .expect("padded MPEG fixture");
    for index in [300_i64, 800, 990] {
        let target = Timestamp::new(index * 1152 + 576 - 529);
        let seeked = reader
            .seek(
                SeekMode::Coarse,
                SeekTo::Timestamp {
                    ts: target,
                    track_id: 0,
                },
            )
            .expect("coarse seek");
        let packet = reader
            .next_packet()
            .expect("landed read")
            .expect("landed packet");
        let end = packet.data.len();
        let frame = u32::from_be_bytes(packet.data[end - 4..].try_into().expect("frame ID"));
        assert_eq!(seeked.actual_ts.get(), i64::from(frame) * 1152 - 529);
        assert_eq!(packet.pts, seeked.actual_ts);
    }
}

#[kithara::test]
#[case::constant_would_block(false, io::ErrorKind::WouldBlock)]
#[case::constant_interrupted(false, io::ErrorKind::Interrupted)]
#[case::xing_would_block(true, io::ErrorKind::WouldBlock)]
#[case::xing_interrupted(true, io::ErrorKind::Interrupted)]
fn coarse_seeks_jump_to_the_target_without_reading_skipped_bytes(
    #[case] xing: bool,
    #[case] transient: io::ErrorKind,
) {
    let frames: Vec<_> = (0..1000)
        .map(|index| {
            frame(if xing {
                if index < 500 { 14 } else { 1 }
            } else {
                9
            })
        })
        .collect();
    let mut bytes = if xing { frame(9) } else { Vec::new() };
    let origin = bytes.len();
    let offsets: Vec<_> = std::iter::once(origin)
        .chain(frames.iter().scan(origin, |offset, frame| {
            *offset += frame.len();
            Some(*offset)
        }))
        .collect();
    bytes.extend(frames.concat());
    if xing {
        let total = u32::try_from(bytes.len()).expect("Xing byte length fits u32");
        bytes[36..40].copy_from_slice(b"Xing");
        bytes[40..44].copy_from_slice(&7_u32.to_be_bytes());
        bytes[44..48].copy_from_slice(&1000_u32.to_be_bytes());
        bytes[48..52].copy_from_slice(&total.to_be_bytes());
        for (index, offset) in offsets.iter().step_by(10).take(100).enumerate() {
            bytes[52 + index] =
                u8::try_from(256 * offset / bytes.len()).expect("TOC fraction fits u8");
        }
    }
    let total = bytes.len() as u64;
    let available = Arc::new(Mutex::new(0..65536));
    let seeks = Arc::new(Mutex::new(Vec::new()));
    let mut control = MpaReader::try_new(
        MediaSourceStream::new(
            Box::new(Cursor::new(bytes.clone())),
            MediaSourceStreamOptions::default(),
        ),
        FormatOptions::default(),
    )
    .expect("uninterrupted fixture");
    let source = SparseSource {
        cursor: Cursor::new(bytes),
        available: Arc::clone(&available),
        seeks: Arc::clone(&seeks),
        transient,
    };
    let mut reader = MpaReader::try_new(
        MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default()),
        FormatOptions::default(),
    )
    .expect("MPEG fixture");
    for index in [800, 300, 990] {
        let byte = offsets[index] as u64;
        let start = byte.saturating_sub(16384);
        *available.lock().expect("availability") = start..start + 1;
        seeks.lock().expect("seek log").clear();
        let required = Timestamp::new(index as i64 * 1152 + 576 - 529);
        let target = || SeekTo::Timestamp {
            ts: required,
            track_id: 0,
        };
        assert!(
            matches!(reader.seek(SeekMode::Coarse, target()), Err(symphonia_core::errors::Error::IoError(error)) if error.kind() == transient)
        );
        *available.lock().expect("availability") = start..total;
        let uninterrupted = control
            .seek(SeekMode::Coarse, target())
            .expect("uninterrupted seek");
        let seeked = reader
            .seek(
                SeekMode::Coarse,
                SeekTo::Timestamp {
                    ts: required,
                    track_id: 0,
                },
            )
            .expect("byte seek must skip the unavailable gap");
        assert!(seeked.actual_ts <= required);
        assert_eq!(seeked.actual_ts, uninterrupted.actual_ts);
        assert!(required.get() - seeked.actual_ts.get() < 12 * 1152);
        let positions = seeks.lock().expect("seek log");
        assert!(
            positions.iter().any(|pos| pos.abs_diff(byte) < 16384),
            "seek must jump near frame {index}: {positions:?}"
        );
        drop(positions);
        let packet = reader
            .next_packet()
            .expect("packet read")
            .expect("target packet");
        assert_eq!(packet.pts, seeked.actual_ts);
        assert_eq!(packet.data.len(), frames[index].len());
        let expected = control
            .next_packet()
            .expect("uninterrupted read")
            .expect("uninterrupted packet");
        assert_eq!(packet.data.as_ref(), expected.data.as_ref());
    }
}

fn tagged_xing_fixture(include_bytes_and_toc: bool) -> (Vec<u8>, Vec<Vec<u8>>, Vec<usize>) {
    let frames: Vec<_> = (0_u32..1000)
        .map(|index| {
            let mut pkt = frame(if include_bytes_and_toc && index >= 500 {
                1
            } else if include_bytes_and_toc {
                14
            } else {
                9
            });
            let end = pkt.len();
            pkt[end - 4..].copy_from_slice(&index.to_be_bytes());
            pkt
        })
        .collect();
    let mut bytes = frame(9);
    let origin = bytes.len();
    let offsets: Vec<_> = std::iter::once(origin)
        .chain(frames.iter().scan(origin, |offset, pkt| {
            *offset += pkt.len();
            Some(*offset)
        }))
        .collect();
    bytes.extend(frames.concat());
    bytes[36..40].copy_from_slice(b"Xing");
    bytes[44..48].copy_from_slice(&1000_u32.to_be_bytes());
    if include_bytes_and_toc {
        let total = u32::try_from(bytes.len()).expect("Xing byte length fits u32");
        bytes[40..44].copy_from_slice(&7_u32.to_be_bytes());
        bytes[48..52].copy_from_slice(&total.to_be_bytes());
        for (index, offset) in offsets.iter().step_by(10).take(100).enumerate() {
            bytes[52 + index] =
                u8::try_from(256 * offset / bytes.len()).expect("TOC fraction fits u8");
        }
    } else {
        bytes[40..44].copy_from_slice(&1_u32.to_be_bytes());
    }
    (bytes, frames, offsets)
}

#[kithara::test]
fn coarse_seek_uses_xing_index_when_source_byte_len_is_unknown() {
    use symphonia_core::errors::{Error, SeekErrorKind};

    let (xing_bytes, frames, _) = tagged_xing_fixture(true);
    let mut control = MpaReader::try_new(
        MediaSourceStream::new(
            Box::new(Cursor::new(xing_bytes.clone())),
            MediaSourceStreamOptions::default(),
        ),
        FormatOptions::default(),
    )
    .expect("known-length Xing reader");
    let mut reader = MpaReader::try_new(
        MediaSourceStream::new(
            Box::new(UnknownLenSource {
                cursor: Cursor::new(xing_bytes),
            }),
            MediaSourceStreamOptions::default(),
        ),
        FormatOptions::default(),
    )
    .expect("unknown-length Xing reader");

    for index in [800_i64, 300, 990] {
        let target = || SeekTo::Timestamp {
            ts: Timestamp::new(index * 1152 + 576 - 529),
            track_id: 0,
        };
        let expected = control
            .seek(SeekMode::Coarse, target())
            .expect("control coarse seek");
        let actual = reader
            .seek(SeekMode::Coarse, target())
            .expect("coarse seek must use Xing index even when byte_len is None");
        assert_eq!(actual.actual_ts, expected.actual_ts);

        let expected_pkt = control
            .next_packet()
            .expect("control read")
            .expect("control packet");
        let actual_pkt = reader
            .next_packet()
            .expect("actual read")
            .expect("actual packet");
        assert_eq!(actual_pkt.pts, expected_pkt.pts);
        assert_eq!(actual_pkt.data.as_ref(), expected_pkt.data.as_ref());
        let expected_idx = usize::try_from(index).expect("frame index fits usize");
        assert_eq!(actual_pkt.data.len(), frames[expected_idx].len());
    }

    let (frames_only_bytes, frames_only, _) = tagged_xing_fixture(false);
    let mut frames_only_reader = MpaReader::try_new(
        MediaSourceStream::new(
            Box::new(UnknownLenSource {
                cursor: Cursor::new(frames_only_bytes),
            }),
            MediaSourceStreamOptions::default(),
        ),
        FormatOptions::default(),
    )
    .expect("frames-only Xing reader");
    let target = || SeekTo::Timestamp {
        ts: Timestamp::new(500 * 1152 - 529),
        track_id: 0,
    };
    assert!(matches!(
        frames_only_reader.seek(SeekMode::Coarse, target()),
        Err(Error::SeekError(SeekErrorKind::Unseekable))
    ));
    let accurate = frames_only_reader
        .seek(SeekMode::Accurate, target())
        .expect("accurate seek works without byte geometry");
    let pkt = frames_only_reader
        .next_packet()
        .expect("accurate read")
        .expect("accurate packet");
    assert_eq!(pkt.pts, accurate.actual_ts);
    assert_eq!(pkt.data.as_ref(), frames_only[500].as_slice());
}
