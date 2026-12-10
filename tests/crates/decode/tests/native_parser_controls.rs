#![cfg(not(target_os = "android"))]

use std::{
    fs::{self, File},
    io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom},
    sync::atomic::{AtomicBool, Ordering},
};

use ::kithara::{
    decode::{
        DecodeError, DecodeResult, Decoder, DecoderBackend, DecoderChunkOutcome, DecoderConfig,
        DecoderDuration, DecoderFactory, DecoderSeekOutcome, InputState, PrepareWait,
    },
    platform::{
        sync::{Arc, CondvarGate},
        thread,
        time::Duration,
    },
    resampler::NoResamplerBackend,
    stream::{AudioCodec, ContainerFormat, MediaInfo, NotReadyCause, PendingReason, ReaderControl},
};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use kithara_test_fixtures::assets::{
    signal_profile_flac_flac_44100_2ch_24bit, signal_profile_m4a_aac_44100_2ch,
    signal_profile_mp3_libmp3lame_44100_1ch, signal_profile_ogg_vorbis_44100_2ch,
    signal_profile_wav_pcm_s16le_44100_2ch_16bit,
};
use kithara_test_utils::{TestTempDir, kithara};

#[derive(Debug, PartialEq, Eq)]
struct DecodedTrace {
    sample_bits: Vec<u32>,
    chunks: Vec<(u64, Duration, Duration, u32)>,
    duration: Option<DecoderDuration>,
    media_origin: Option<Duration>,
    initial_origin: Option<(Duration, Duration)>,
    timeline_gap_frames: u64,
}

fn symphonia_decoder_with_gapless<R>(
    source: R,
    codec: AudioCodec,
    container: ContainerFormat,
    control: Option<ReaderControl>,
    gapless: bool,
) -> Box<dyn Decoder>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let info = MediaInfo::builder()
        .codec(codec)
        .container(container)
        .build();
    let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools())
        .gapless(gapless)
        .maybe_reader_control(control)
        .build();
    DecoderFactory::create_from_media_info(source, &info, config).expect("symphonia decoder")
}

fn symphonia_decoder<R>(
    source: R,
    codec: AudioCodec,
    container: ContainerFormat,
    control: Option<ReaderControl>,
) -> Box<dyn Decoder>
where
    R: Read + Seek + Send + Sync + 'static,
{
    symphonia_decoder_with_gapless(source, codec, container, control, true)
}

#[kithara::hang_watchdog]
fn poll_next_chunk(decoder: &mut dyn Decoder) -> DecodeResult<DecoderChunkOutcome> {
    loop {
        hang_tick!();
        decoder.prepare_next_chunk_with_wait(PrepareWait::Poll);
        match decoder.next_chunk_prepared()? {
            DecoderChunkOutcome::Advanced => continue,
            DecoderChunkOutcome::Pending(
                PendingReason::Retry | PendingReason::NotReady(NotReadyCause::OperationPending),
            ) => {
                thread::yield_runnable();
            }
            outcome => return Ok(outcome),
        }
    }
}

#[kithara::hang_watchdog]
fn poll_seek(decoder: &mut dyn Decoder, pos: Duration) -> DecodeResult<DecoderSeekOutcome> {
    let mut outcome = decoder.seek_with_wait(pos, PrepareWait::Poll)?;
    while matches!(outcome, DecoderSeekOutcome::Pending(_)) {
        hang_tick!();
        if let Some(settled) = decoder.prepare_seek_with_wait(PrepareWait::Poll)? {
            outcome = settled;
        } else {
            thread::yield_runnable();
        }
    }
    Ok(outcome)
}

#[kithara::hang_watchdog]
fn drain_trace(decoder: &mut dyn Decoder, wait: PrepareWait) -> DecodeResult<DecodedTrace> {
    let mut sample_bits = Vec::new();
    let mut chunks = Vec::new();
    loop {
        hang_tick!();
        let outcome = match wait {
            PrepareWait::Wait => decoder.next_chunk()?,
            PrepareWait::Poll => poll_next_chunk(decoder)?,
        };
        match outcome {
            DecoderChunkOutcome::Chunk(chunk) => {
                chunks.push((
                    chunk.meta.frame_offset,
                    chunk.meta.timestamp,
                    chunk.meta.end_timestamp,
                    chunk.meta.frames,
                ));
                sample_bits.extend(chunk.samples.iter().map(|sample| sample.to_bits()));
                hang_reset!();
            }
            DecoderChunkOutcome::Advanced => continue,
            DecoderChunkOutcome::Eof => break,
            DecoderChunkOutcome::Pending(reason) => {
                panic!("resident fixture must not surface non-retry pending: {reason:?}");
            }
        }
    }
    let sticky_eof = match wait {
        PrepareWait::Wait => decoder.next_chunk()?,
        PrepareWait::Poll => poll_next_chunk(decoder)?,
    };
    assert!(matches!(sticky_eof, DecoderChunkOutcome::Eof));

    Ok(DecodedTrace {
        sample_bits,
        chunks,
        duration: decoder.duration(),
        media_origin: decoder.media_origin(),
        initial_origin: decoder
            .initial_pcm_origin()
            .map(|origin| (origin.position(), origin.comparison_base())),
        timeline_gap_frames: decoder.timeline_gap_frames(),
    })
}

fn fixture_bytes(codec: AudioCodec) -> &'static [u8] {
    match codec {
        AudioCodec::Pcm => signal_profile_wav_pcm_s16le_44100_2ch_16bit().bytes(),
        AudioCodec::AacLc => signal_profile_m4a_aac_44100_2ch().bytes(),
        AudioCodec::Mp3 => signal_profile_mp3_libmp3lame_44100_1ch().bytes(),
        AudioCodec::Flac => signal_profile_flac_flac_44100_2ch_24bit().bytes(),
        AudioCodec::Vorbis => signal_profile_ogg_vorbis_44100_2ch().bytes(),
        other => panic!("unexpected fixture codec: {other:?}"),
    }
}

#[kithara::test(native)]
#[case::wav(AudioCodec::Pcm, ContainerFormat::Wav)]
#[case::aac_m4a(AudioCodec::AacLc, ContainerFormat::Mp4)]
#[case::mp3(AudioCodec::Mp3, ContainerFormat::MpegAudio)]
#[case::flac(AudioCodec::Flac, ContainerFormat::Flac)]
#[case::vorbis(AudioCodec::Vorbis, ContainerFormat::Ogg)]
fn poll_and_wait_produce_byte_identical_pcm_timestamps_and_eof(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
) {
    let bytes = fixture_bytes(codec);
    let mut wait_dec = symphonia_decoder(Cursor::new(bytes), codec, container, None);
    let mut poll_dec = symphonia_decoder(Cursor::new(bytes), codec, container, None);

    let expected = drain_trace(wait_dec.as_mut(), PrepareWait::Wait).expect("wait decode");
    let actual = drain_trace(poll_dec.as_mut(), PrepareWait::Poll).expect("poll decode");

    assert!(!expected.sample_bits.is_empty());
    assert!(!expected.chunks.is_empty());
    assert_eq!(actual, expected);
}

fn wav_data_offset(bytes: &[u8]) -> usize {
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().expect("chunk len"));
        if &bytes[offset..offset + 4] == b"data" {
            return offset + 8;
        }
        let len = usize::try_from(len).expect("chunk size");
        offset += 8 + len + (len & 1);
    }
    panic!("WAV fixture has no data chunk");
}

#[kithara::test(native)]
#[case::wait(PrepareWait::Wait)]
#[case::poll(PrepareWait::Poll)]
#[kithara::hang_watchdog]
fn partial_stream_error_preserves_prior_pcm_before_terminal_error(#[case] wait: PrepareWait) {
    const PACKET_BYTES: usize = 1_152 * 4;
    const VALID_PACKETS: usize = 2;

    // Keep full RIFF/data headers so Symphonia reads the 1-byte trailing tail instead of EOF.
    let full = signal_profile_wav_pcm_s16le_44100_2ch_16bit().bytes();
    let header_bytes = wav_data_offset(full);
    let truncated = full[..header_bytes + VALID_PACKETS * PACKET_BYTES + 1].to_vec();

    let mut reference = symphonia_decoder(
        Cursor::new(full),
        AudioCodec::Pcm,
        ContainerFormat::Wav,
        None,
    );
    let mut expected_bits = Vec::new();
    let mut expected_chunks = Vec::new();
    while expected_bits.len() < VALID_PACKETS * PACKET_BYTES / 2 {
        let DecoderChunkOutcome::Chunk(chunk) =
            reference.next_chunk().expect("reference WAV chunk")
        else {
            panic!("expected reference WAV chunk");
        };
        expected_chunks.push((
            chunk.meta.frame_offset,
            chunk.meta.timestamp,
            chunk.meta.frames,
        ));
        expected_bits.extend(chunk.samples.iter().map(|sample| sample.to_bits()));
    }

    let mut decoder = symphonia_decoder(
        Cursor::new(truncated),
        AudioCodec::Pcm,
        ContainerFormat::Wav,
        None,
    );
    let mut actual_bits = Vec::new();
    let mut actual_chunks = Vec::new();
    let error = loop {
        hang_tick!();
        let outcome = match wait {
            PrepareWait::Wait => decoder.next_chunk(),
            PrepareWait::Poll => poll_next_chunk(decoder.as_mut()),
        };
        match outcome {
            Ok(DecoderChunkOutcome::Chunk(chunk)) => {
                actual_chunks.push((
                    chunk.meta.frame_offset,
                    chunk.meta.timestamp,
                    chunk.meta.frames,
                ));
                actual_bits.extend(chunk.samples.iter().map(|sample| sample.to_bits()));
                hang_reset!();
            }
            Ok(DecoderChunkOutcome::Advanced) => continue,
            Ok(DecoderChunkOutcome::Eof) => {
                panic!("incomplete WAV block must surface terminal error, not Eof");
            }
            Ok(DecoderChunkOutcome::Pending(reason)) => {
                panic!("in-memory truncated source must not yield pending: {reason:?}");
            }
            Err(error) => break error,
        }
    };

    assert!(
        matches!(error, DecodeError::Backend { .. }),
        "incomplete WAV block must preserve backend DecodeError, got: {error:?}"
    );
    assert_eq!(actual_chunks, expected_chunks);
    assert_eq!(actual_bits, expected_bits);
}

struct GatedSource {
    cursor: Cursor<&'static [u8]>,
    gate_byte: u64,
    armed: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

impl Read for GatedSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.cursor.position();
        if self.armed.load(Ordering::Acquire) && pos >= self.gate_byte {
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                PendingReason::NotReady(NotReadyCause::SourcePending),
            ));
        }
        let max_len = if self.armed.load(Ordering::Acquire) && pos < self.gate_byte {
            usize::try_from(self.gate_byte - pos).unwrap_or(usize::MAX)
        } else {
            usize::MAX
        };
        let len = buf.len().min(max_len);
        self.cursor.read(&mut buf[..len])
    }
}

impl Seek for GatedSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(pos)
    }
}

impl Drop for GatedSource {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

#[kithara::test(native)]
#[kithara::hang_watchdog]
fn held_packet2_delivers_first_packet_and_retires_on_cancel_without_releasing_packet2() {
    const PACKET_BYTES: u64 = 1_152 * 4;

    let bytes = signal_profile_wav_pcm_s16le_44100_2ch_16bit().bytes();
    let gate_byte = u64::try_from(wav_data_offset(bytes)).expect("wav header") + PACKET_BYTES + 128;
    let armed = Arc::new(AtomicBool::new(true));
    let dropped = Arc::new(AtomicBool::new(false));
    let control = ReaderControl::new(None);
    let source = GatedSource {
        cursor: Cursor::new(bytes),
        gate_byte,
        armed: Arc::clone(&armed),
        dropped: Arc::clone(&dropped),
    };
    let mut decoder = symphonia_decoder(
        source,
        AudioCodec::Pcm,
        ContainerFormat::Wav,
        Some(control.clone()),
    );

    let first = match poll_next_chunk(decoder.as_mut()).expect("first WAV packet") {
        DecoderChunkOutcome::Chunk(chunk) => chunk,
        other => panic!("expected first WAV chunk while packet 2 is held, got: {other:?}"),
    };
    assert_eq!(first.meta.frame_offset, 0);
    assert_eq!(first.meta.frames, 1_152);
    assert!(
        armed.load(Ordering::Acquire),
        "packet 2 gate must remain held"
    );
    assert!(!dropped.load(Ordering::Acquire));

    let mut reference = symphonia_decoder(
        Cursor::new(bytes),
        AudioCodec::Pcm,
        ContainerFormat::Wav,
        None,
    );
    let DecoderChunkOutcome::Chunk(expected_first) =
        reference.next_chunk().expect("reference first WAV chunk")
    else {
        panic!("expected reference first chunk");
    };
    assert_eq!(
        first
            .samples
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>(),
        expected_first
            .samples
            .iter()
            .map(|sample| sample.to_bits())
            .collect::<Vec<_>>()
    );

    while control.pending_reason() != Some(PendingReason::NotReady(NotReadyCause::SourcePending)) {
        hang_tick!();
        decoder.prepare_next_chunk_with_wait(PrepareWait::Poll);
        match decoder.next_chunk_prepared() {
            Ok(DecoderChunkOutcome::Pending(_)) => thread::yield_runnable(),
            other => panic!("packet 2 is held and must stay pending, got: {other:?}"),
        }
    }
    hang_reset!();
    assert_eq!(decoder.input_state(), InputState::Busy);

    let mut state = decoder.release_input();
    assert!(matches!(state, InputState::Retiring | InputState::Retired));
    assert!(control.is_cancelled());
    while state != InputState::Retired {
        hang_tick!();
        thread::yield_runnable();
        state = decoder.release_input();
    }
    while !dropped.load(Ordering::Acquire) {
        hang_tick!();
        thread::yield_runnable();
    }
    assert!(
        armed.load(Ordering::Acquire),
        "retirement must complete without ever releasing packet 2"
    );
}

struct OpaqueBlockedSource {
    cursor: Cursor<&'static [u8]>,
    gate_byte: u64,
    entered: Arc<CondvarGate<bool>>,
    unblock: Arc<CondvarGate<bool>>,
    dropped: Arc<AtomicBool>,
    blocked_once: Arc<AtomicBool>,
}

impl Read for OpaqueBlockedSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.cursor.position();
        if pos >= self.gate_byte && !self.blocked_once.swap(true, Ordering::AcqRel) {
            *self.entered.lock() = true;
            self.entered.notify_all();
            let mut guard = self.unblock.lock();
            while !*guard {
                guard = self.unblock.wait(guard);
            }
            drop(guard);
        }
        let max_len = if pos < self.gate_byte {
            usize::try_from(self.gate_byte - pos).unwrap_or(usize::MAX)
        } else {
            usize::MAX
        };
        let len = buf.len().min(max_len);
        self.cursor.read(&mut buf[..len])
    }
}

impl Seek for OpaqueBlockedSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(pos)
    }
}

impl Drop for OpaqueBlockedSource {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

#[kithara::test(native)]
#[kithara::hang_watchdog]
fn opaque_blocked_reader_retires_after_caller_unblock() {
    const PACKET_BYTES: u64 = 1_152 * 4;

    let bytes = signal_profile_wav_pcm_s16le_44100_2ch_16bit().bytes();
    let gate_byte = u64::try_from(wav_data_offset(bytes)).expect("wav header") + PACKET_BYTES + 128;
    let entered = Arc::new(CondvarGate::new(false));
    let unblock = Arc::new(CondvarGate::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let control = ReaderControl::new(None);
    let source = OpaqueBlockedSource {
        cursor: Cursor::new(bytes),
        gate_byte,
        entered: Arc::clone(&entered),
        unblock: Arc::clone(&unblock),
        dropped: Arc::clone(&dropped),
        blocked_once: Arc::new(AtomicBool::new(false)),
    };
    let mut decoder = symphonia_decoder(
        source,
        AudioCodec::Pcm,
        ContainerFormat::Wav,
        Some(control.clone()),
    );

    let first = match poll_next_chunk(decoder.as_mut()).expect("first opaque WAV packet") {
        DecoderChunkOutcome::Chunk(chunk) => chunk,
        other => panic!("expected first WAV chunk, got: {other:?}"),
    };
    assert_eq!(first.meta.frames, 1_152);

    while !*entered.lock() {
        hang_tick!();
        decoder.prepare_next_chunk_with_wait(PrepareWait::Poll);
        match decoder.next_chunk_prepared() {
            Ok(DecoderChunkOutcome::Pending(_)) => thread::yield_runnable(),
            other => panic!("blocked opaque read must stay pending, got: {other:?}"),
        }
    }
    hang_reset!();
    assert_eq!(decoder.input_state(), InputState::Busy);
    assert_eq!(decoder.release_input(), InputState::Busy);

    drop(decoder);
    assert!(control.is_cancelled());
    assert!(!dropped.load(Ordering::Acquire));

    *unblock.lock() = true;
    unblock.notify_all();
    while !dropped.load(Ordering::Acquire) {
        hang_tick!();
        thread::yield_runnable();
    }
}

#[kithara::test(native)]
#[case::wav(AudioCodec::Pcm, ContainerFormat::Wav)]
#[case::mp3(AudioCodec::Mp3, ContainerFormat::MpegAudio)]
#[case::aac_m4a(AudioCodec::AacLc, ContainerFormat::Mp4)]
#[kithara::hang_watchdog]
fn seek_and_resumed_pcm_match_under_poll_and_wait(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
) {
    let bytes = fixture_bytes(codec);
    let mut wait_dec = symphonia_decoder(Cursor::new(bytes), codec, container, None);
    let mut poll_dec = symphonia_decoder(Cursor::new(bytes), codec, container, None);

    for target_ms in [1_500_u64, 0, 3_000] {
        let target = Duration::from_millis(target_ms);
        let wait_seek = wait_dec.seek(target).expect("wait seek");
        let poll_seek = poll_seek(poll_dec.as_mut(), target).expect("poll seek");
        if container == ContainerFormat::Mp4 {
            // `IsoMp4Reader::seek` updates its in-memory sample index lazily without seeking
            // `MediaSourceStream`, so `landed_byte` reflects the active pre-seek read cursor.
            let (
                DecoderSeekOutcome::Landed {
                    landed_at: expected_at,
                    landed_frame: expected_frame,
                    landed_byte: expected_byte,
                    preroll: expected_preroll,
                    clock: expected_clock,
                },
                DecoderSeekOutcome::Landed {
                    landed_at: actual_at,
                    landed_frame: actual_frame,
                    landed_byte: actual_byte,
                    preroll: actual_preroll,
                    clock: actual_clock,
                },
            ) = (wait_seek, poll_seek)
            else {
                panic!("expected Landed Mp4 seek outcomes: wait={wait_seek:?} poll={poll_seek:?}");
            };
            assert!(expected_byte.is_some() && actual_byte.is_some());
            assert_eq!(
                (actual_at, actual_frame, actual_preroll, actual_clock),
                (
                    expected_at,
                    expected_frame,
                    expected_preroll,
                    expected_clock
                ),
                "seek target {target_ms}ms"
            );
        } else {
            assert_eq!(poll_seek, wait_seek, "seek target {target_ms}ms");
        }

        for chunk_index in 0..8 {
            hang_tick!();
            let wait_chunk = wait_dec.next_chunk().expect("wait post-seek chunk");
            let poll_chunk = poll_next_chunk(poll_dec.as_mut()).expect("poll post-seek chunk");
            match (wait_chunk, poll_chunk) {
                (DecoderChunkOutcome::Chunk(expected), DecoderChunkOutcome::Chunk(actual)) => {
                    assert_eq!(
                        actual.meta.frame_offset, expected.meta.frame_offset,
                        "target {target_ms}ms chunk {chunk_index}"
                    );
                    assert_eq!(
                        actual.meta.timestamp, expected.meta.timestamp,
                        "target {target_ms}ms chunk {chunk_index}"
                    );
                    assert_eq!(
                        actual
                            .samples
                            .iter()
                            .map(|s| s.to_bits())
                            .collect::<Vec<_>>(),
                        expected
                            .samples
                            .iter()
                            .map(|s| s.to_bits())
                            .collect::<Vec<_>>(),
                        "target {target_ms}ms chunk {chunk_index}"
                    );
                    hang_reset!();
                }
                (DecoderChunkOutcome::Eof, DecoderChunkOutcome::Eof) => break,
                (expected, actual) => panic!(
                    "mismatched post-seek outcome at {target_ms}ms chunk {chunk_index}: expected={expected:?} actual={actual:?}"
                ),
            }
        }
    }
}

#[kithara::test(native)]
#[case::wav(AudioCodec::Pcm, ContainerFormat::Wav)]
#[case::mp3(AudioCodec::Mp3, ContainerFormat::MpegAudio)]
fn file_and_memory_inputs_share_native_parser_path_without_local_bypass(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
) {
    let bytes = fixture_bytes(codec);
    let temp_dir = TestTempDir::new();
    let file_path = temp_dir.path().join("native-fixture.bin");
    fs::write(&file_path, bytes).expect("write fixture file");

    let mut mem_wait = symphonia_decoder(Cursor::new(bytes), codec, container, None);
    let mut file_wait = symphonia_decoder(
        File::open(&file_path).expect("open fixture file wait"),
        codec,
        container,
        None,
    );
    let mut file_poll = symphonia_decoder(
        File::open(&file_path).expect("open fixture file poll"),
        codec,
        container,
        None,
    );

    let expected = drain_trace(mem_wait.as_mut(), PrepareWait::Wait).expect("mem wait trace");
    let file_wait_trace =
        drain_trace(file_wait.as_mut(), PrepareWait::Wait).expect("file wait trace");
    let file_poll_trace =
        drain_trace(file_poll.as_mut(), PrepareWait::Poll).expect("file poll trace");

    assert_eq!(file_wait_trace, expected);
    assert_eq!(file_poll_trace, expected);
    assert_eq!(mem_wait.input_state(), InputState::Idle);
    assert_eq!(file_wait.input_state(), InputState::Idle);
    assert_eq!(file_poll.input_state(), InputState::Idle);
}

#[kithara::test(native)]
#[case::mp3(AudioCodec::Mp3, ContainerFormat::MpegAudio)]
#[case::aac_m4a(AudioCodec::AacLc, ContainerFormat::Mp4)]
#[case::flac(AudioCodec::Flac, ContainerFormat::Flac)]
#[case::vorbis(AudioCodec::Vorbis, ContainerFormat::Ogg)]
fn gapless_trim_preroll_and_past_eof_match_under_poll_and_wait(
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
) {
    let bytes = fixture_bytes(codec);
    let mut wait_dec =
        symphonia_decoder_with_gapless(Cursor::new(bytes), codec, container, None, false);
    let mut poll_dec =
        symphonia_decoder_with_gapless(Cursor::new(bytes), codec, container, None, false);

    let expected = drain_trace(wait_dec.as_mut(), PrepareWait::Wait).expect("raw wait trace");
    let actual = drain_trace(poll_dec.as_mut(), PrepareWait::Poll).expect("raw poll trace");
    assert_eq!(actual, expected);

    let past_eof = Duration::from_secs(600);
    match (
        wait_dec.seek(past_eof),
        poll_seek(poll_dec.as_mut(), past_eof),
    ) {
        (Ok(wait_outcome), Ok(poll_outcome)) => {
            assert_eq!(poll_outcome, wait_outcome);
            if matches!(wait_outcome, DecoderSeekOutcome::PastEof { .. }) {
                assert!(matches!(
                    wait_dec.next_chunk().expect("wait sticky eof"),
                    DecoderChunkOutcome::Eof
                ));
                assert!(matches!(
                    poll_next_chunk(poll_dec.as_mut()).expect("poll sticky eof"),
                    DecoderChunkOutcome::Eof
                ));
            }
        }
        (
            Err(DecodeError::SeekOutOfRange {
                detail: wait_detail,
            }),
            Err(DecodeError::SeekOutOfRange {
                detail: poll_detail,
            }),
        ) => assert_eq!(poll_detail, wait_detail),
        (wait_res, poll_res) => panic!(
            "mismatched past-eof seek under Wait vs Poll: wait={wait_res:?} poll={poll_res:?}"
        ),
    }
}
