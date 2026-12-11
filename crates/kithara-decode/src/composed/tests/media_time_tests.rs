use kithara_bufpool::SampleBuffer;
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
use kithara_stream::{AudioCodec, PrerollHint};
use kithara_test_fixtures::mock_fixtures::zero_packet;
use kithara_test_utils::kithara;

use super::{
    ComposedDecoder, DecoderRuntime,
    seek_trim_tests::{BoundaryFrame, BoundaryFrameDemuxer, test_spec, track_with_rate},
    test_counting_codec::CountingCodec,
};
use crate::{
    CodecPriming, DecodeResult, Decoder, DecoderChunkOutcome,
    codec::FrameCodec,
    demuxer::{DemuxOutcome, DemuxSeekOutcome, Demuxer, TrackInfo},
    fmp4::parsing::{CodecConfig, Fmp4InitInfo},
};

struct NativeClock {
    inner: BoundaryFrameDemuxer,
    media_origin: Option<Duration>,
    duration: crate::DecoderDuration,
}

impl Demuxer for NativeClock {
    fn duration(&self) -> Option<crate::DecoderDuration> {
        Some(self.duration)
    }

    fn media_origin(&self) -> Option<Duration> {
        self.media_origin
    }

    fn seek(&mut self, target: Duration, _priming: CodecPriming) -> DecodeResult<DemuxSeekOutcome> {
        self.inner.idx = 0;
        Ok(DemuxSeekOutcome::Landed {
            landed_at: target,
            landed_byte: None,
            preroll: PrerollHint::NotNeeded,
        })
    }

    delegate::delegate! {
        to self.inner {
            fn next_frame(&mut self) -> DecodeResult<DemuxOutcome<'_>>;
            fn track_info(&self) -> &TrackInfo;
        }
    }
}

struct RebasedCodec {
    inner: CountingCodec,
    rebase: Option<Duration>,
    algorithmic: u64,
    gapless: Option<crate::GaplessInfo>,
    pts: Option<Duration>,
}

impl FrameCodec for RebasedCodec {
    fn decode_frame(
        &mut self,
        frame: crate::demuxer::Frame<'_>,
        metadata: crate::demuxer::PacketMetadata,
        out: &mut SampleBuffer,
    ) -> DecodeResult<crate::codec::DecodedPacket> {
        let decoded = self.inner.decode_frame(frame, metadata, out)?;
        self.pts = Some(frame.pts);
        Ok(decoded)
    }

    fn decoded_pts(&self) -> Option<Duration> {
        self.pts
    }

    fn decoder_algo_delay(&self, _: AudioCodec) -> u64 {
        self.algorithmic
    }

    fn flush(&mut self) -> DecodeResult<()> {
        self.inner.flush()?;
        self.pts = None;
        Ok(())
    }

    fn media_time_rebase(&self) -> Option<Duration> {
        self.rebase
    }

    fn track_info(&self) -> crate::DecoderTrackInfo {
        crate::DecoderTrackInfo {
            gapless: self.gapless,
            ..Default::default()
        }
    }

    delegate::delegate! {
        to self.inner {
            fn spec(&self) -> AudioSpec;
        }
    }
}

#[kithara::test]
#[case::native_identity(Some(0), Some(0), Some(0))]
#[case::native_mpeg_shift(Some(1_105), Some(0), Some(1_105))]
#[case::codec_rebases_removed_head(Some(1_105), Some(529), Some(576))]
#[case::unknown_native_translation(None, Some(0), None)]
#[case::unknown_codec_translation(Some(1_105), None, None)]
#[case::unrepresentable_media_zero(Some(0), Some(529), None)]
fn media_zero_uses_native_translation_and_codec_rebase_without_observing_pcm(
    zero_packet: &'static [u8],
    #[case] native: Option<u64>,
    #[case] removed: Option<u64>,
    #[case] expected: Option<u64>,
) {
    let spec = test_spec(1_000);
    let samples = [0.25, -0.5];
    let demuxer = NativeClock {
        inner: BoundaryFrameDemuxer {
            track: track_with_rate(1_000),
            frames: vec![BoundaryFrame {
                pts: Duration::from_millis(1_200),
                duration: Duration::from_millis(2),
            }],
            held: zero_packet.to_vec(),
            idx: 0,
        },
        media_origin: native.map(Duration::from_millis),
        duration: crate::DecoderDuration::MediaEnd(Duration::from_secs(2)),
    };
    let codec = RebasedCodec {
        inner: CountingCodec::new(samples.to_vec(), spec, 2),
        rebase: removed.map(Duration::from_millis),
        algorithmic: 0,
        gapless: None,
        pts: None,
    };
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    let expected = expected.map(Duration::from_millis);
    assert_eq!(decoder.media_origin(), expected);
    assert_eq!(
        decoder.duration(),
        Some(crate::DecoderDuration::MediaEnd(Duration::from_secs(2)))
    );
    assert_eq!(decoder.initial_pcm_origin(), None);
    assert_eq!(
        decoder.duration(),
        Some(crate::DecoderDuration::MediaEnd(Duration::from_secs(2)))
    );

    decoder
        .seek(Duration::from_millis(1_200))
        .expect("seek before original PCM");
    assert_eq!(decoder.media_origin(), expected);
    assert_eq!(decoder.initial_pcm_origin(), None);
    let DecoderChunkOutcome::Chunk(first) = decoder.next_chunk().expect("sought PCM") else {
        panic!("sought PCM chunk");
    };
    assert_eq!(first.meta.media_origin, expected);
    assert_eq!(first.meta.timestamp, Duration::from_millis(1_200));
    assert_eq!(first.meta.frame_offset, 1_200);
    assert_eq!(first.samples.as_ref(), samples.as_slice());
    assert_eq!(decoder.initial_pcm_origin(), None);

    decoder
        .seek(Duration::ZERO)
        .expect("return to original coordinate");
    let DecoderChunkOutcome::Chunk(replayed) = decoder.next_chunk().expect("replayed PCM") else {
        panic!("replayed PCM chunk");
    };
    assert_eq!(decoder.media_origin(), expected);
    assert_eq!(replayed.meta.media_origin, expected);
    assert_eq!(replayed.meta.timestamp, first.meta.timestamp);
    assert_eq!(replayed.samples.as_ref(), first.samples.as_ref());
}

#[kithara::test]
#[case::cold(false)]
#[case::prepared(true)]
fn settled_profile_projects_an_equal_provisional_delay(
    zero_packet: &'static [u8],
    #[case] prepared: bool,
) {
    let spec = test_spec(48_000);
    let make_decoder = || {
        let mut track = track_with_rate(48_000);
        track.codec = AudioCodec::AacLc;
        let demuxer = NativeClock {
            inner: BoundaryFrameDemuxer {
                track,
                frames: vec![BoundaryFrame {
                    pts: Duration::ZERO,
                    duration: spec.duration_for(4_096).expect("packet span"),
                }],
                held: zero_packet.to_vec(),
                idx: 0,
            },
            media_origin: Some(Duration::ZERO),
            duration: crate::DecoderDuration::RawLength(Duration::from_secs(1)),
        };
        ComposedDecoder::new(
            demuxer,
            CountingCodec::new(vec![0.25; 4_096], spec, 4_096),
            DecoderRuntime::for_test(),
        )
    };
    let delays = crate::delay::EncoderDelays::default();
    let mut original = make_decoder();
    original.prepare_next_chunk();
    delays
        .resolve(
            &mut original,
            0,
            None,
            &kithara_stream::ReaderControl::new(None),
            |_, _| panic!("a single variant needs no comparison reader"),
        )
        .expect("settled native profile");
    let saved = delays.get(0).expect("saved decision");
    assert_eq!(
        saved.level,
        crate::delay::DelayLevel::Profile {
            reason: crate::delay::DelayReason::NoAnchor
        }
    );
    assert_eq!(saved.frames, 2_112);
    let mut decoder = make_decoder();
    if prepared {
        decoder.prepare_next_chunk();
    }
    assert_eq!(decoder.encoder_delay(), Some(saved));
    assert_eq!(decoder.track_info().gapless, None);
    assert_eq!(decoder.media_origin(), Some(Duration::ZERO));
    assert!(
        delays
            .settle_prepared(&mut decoder, 0)
            .expect("project saved profile")
    );
    let origin = spec.duration_for(saved.frames).expect("saved origin");
    assert_eq!(
        decoder.track_info().gapless,
        Some(crate::GaplessInfo::new(2_112, 0))
    );
    assert_eq!(decoder.media_origin(), Some(origin));
    assert!(
        !delays
            .settle_prepared(&mut decoder, 0)
            .expect("stable projection")
    );
    let DecoderChunkOutcome::Chunk(chunk) = decoder.next_chunk().expect("retained PCM") else {
        panic!("PCM chunk");
    };
    assert_eq!(chunk.meta.media_origin, Some(origin));
}

#[kithara::test]
#[case::unrebased(0)]
#[case::rebased_mp3(529)]
fn declared_tail_survives_a_zero_resolved_leading_trim(#[case] removed: u64) {
    let spec = test_spec(1_000);
    let tail = crate::GaplessInfo::new(0, 7);
    let mut track = track_with_rate(1_000);
    track.codec = AudioCodec::Mp3;
    track.gapless = Some(crate::gapless::DeclaredGapless {
        info: tail,
        rate: spec.sample_rate,
    });
    let demuxer = NativeClock {
        inner: BoundaryFrameDemuxer {
            track,
            frames: Vec::new(),
            held: Vec::new(),
            idx: 0,
        },
        media_origin: Some(Duration::ZERO),
        duration: crate::DecoderDuration::RawLength(Duration::from_secs(2)),
    };
    let codec = RebasedCodec {
        inner: CountingCodec::new(Vec::new(), spec, 0),
        rebase: Some(spec.duration_for(removed).expect("backend rebase")),
        algorithmic: removed,
        gapless: Some(tail),
        pts: None,
    };
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    assert_eq!(decoder.track_info().gapless, Some(tail));
    let delay = decoder.encoder_delay().expect("declared delay");
    assert_eq!(delay.frames, removed);
    decoder
        .set_encoder_delay(delay)
        .expect("settled declaration");
    decoder.seek(Duration::ZERO).expect("reset presentation");
    assert_eq!(decoder.media_origin(), Some(Duration::ZERO));
    assert_eq!(decoder.track_info().gapless, Some(tail));
}

#[kithara::test]
fn encoder_delay_synthetic_edit_replaces_later_metadata_without_accumulating_on_seek() {
    use crate::{
        GaplessInfo,
        delay::{DelayLevel, DelayReason, DiscoveryFailure, EncoderDelay},
        gapless::DeclaredGapless,
    };

    let spec = test_spec(48_000);
    let mut track = track_with_rate(48_000);
    track.gapless = Some(DeclaredGapless {
        info: GaplessInfo::new(1_024, 0),
        rate: spec.sample_rate,
    });
    let declared_origin = spec.duration_for(1_024).expect("declared origin");
    let demuxer = NativeClock {
        inner: BoundaryFrameDemuxer {
            track,
            frames: Vec::new(),
            held: Vec::new(),
            idx: 0,
        },
        media_origin: Some(declared_origin),
        duration: crate::DecoderDuration::MediaEnd(Duration::from_secs(2)),
    };
    let codec = CountingCodec::new(Vec::new(), spec, 0);
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    let settled = EncoderDelay {
        frames: 6_144,
        sample_rate: spec.sample_rate,
        level: DelayLevel::Profile {
            reason: DelayReason::DiscoveryIncomplete {
                variant: 1,
                cause: DiscoveryFailure::MetadataUnavailable,
            },
        },
    };
    let expected_origin = spec.duration_for(settled.frames).expect("settled origin");
    for target in [Duration::ZERO, Duration::from_secs(1), Duration::ZERO] {
        decoder
            .set_encoder_delay(settled)
            .expect("retained decision");
        decoder.seek(target).expect("seek");
        assert_eq!(decoder.media_origin(), Some(expected_origin));
        assert_eq!(
            decoder.track_info().gapless,
            Some(GaplessInfo::new(6_144, 0))
        );
        assert_eq!(
            decoder.duration(),
            Some(crate::DecoderDuration::MediaEnd(
                Duration::from_secs(2) + declared_origin - expected_origin
            ))
        );
    }
}

#[kithara::test]
#[case::symphonia_declared(1_105, 0, Some(576), 1_000, 1_105, false)]
#[case::apple_declared(1_105, 529, Some(576), 1_000, 1_105, false)]
#[case::android_declared(0, 529, Some(576), 1_000, 1_105, false)]
#[case::apple_undeclared(0, 529, None, 1_000, 1_105, false)]
#[case::android_zero_encoder(0, 529, Some(0), 1_000, 529, false)]
#[case::independent_reference_rate(0, 529, Some(200), 500, 465, false)]
#[case::apple_mp4(576, 529, Some(576), 1_000, 1_105, true)]
fn encoder_delay_mp3_projection_uses_one_emitted_clock(
    zero_packet: &'static [u8],
    #[case] native_ms: u64,
    #[case] removed: u64,
    #[case] encoder: Option<u64>,
    #[case] reference_rate: u32,
    #[case] expected_reference: u64,
    #[case] media_end: bool,
) {
    let spec = test_spec(1_000);
    let reference = std::num::NonZeroU32::new(reference_rate).expect("reference rate");
    let mut track = track_with_rate(1_000);
    track.codec = AudioCodec::Mp3;
    let declared = encoder.is_some();
    track.gapless = encoder.map(|frames| crate::gapless::DeclaredGapless {
        info: crate::GaplessInfo::new(frames, 0),
        rate: reference,
    });
    let duration = if media_end {
        crate::DecoderDuration::MediaEnd(Duration::from_secs(2))
    } else {
        crate::DecoderDuration::RawLength(Duration::from_secs(2))
    };
    let rebase = kithara_signal::rescale_frame_round(removed, spec.sample_rate, reference)
        .expect("reference rebase");
    let emitted = kithara_signal::rescale_frame_round(
        expected_reference - rebase,
        reference,
        spec.sample_rate,
    )
    .expect("emitted origin");
    let demuxer = NativeClock {
        inner: BoundaryFrameDemuxer {
            track,
            frames: vec![BoundaryFrame {
                pts: Duration::ZERO,
                duration: spec.duration_for(removed + 2).expect("packet span"),
            }],
            held: zero_packet.to_vec(),
            idx: 0,
        },
        media_origin: Some(Duration::from_millis(native_ms)),
        duration,
    };
    let codec = RebasedCodec {
        inner: CountingCodec::new(vec![0.25, -0.5], spec, 2),
        rebase: Some(spec.duration_for(removed).expect("removed head")),
        algorithmic: 529,
        gapless: declared.then_some(crate::GaplessInfo::new(emitted, 0)),
        pts: None,
    };
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    let delay = decoder.encoder_delay().expect("raw delay");
    assert_eq!(delay.frames, expected_reference);
    decoder
        .set_encoder_delay(delay)
        .expect("settled presentation");
    assert_eq!(
        decoder.media_origin(),
        Some(spec.duration_for(emitted).expect("emitted content zero"))
    );
    let trim = decoder.track_info().gapless;
    assert_eq!(
        trim,
        (emitted != 0).then_some(crate::GaplessInfo::new(emitted, 0))
    );
    let DecoderChunkOutcome::Chunk(first) = decoder.next_chunk().expect("PCM") else {
        panic!("PCM");
    };
    let first_frame = spec
        .frame_at(first.meta.timestamp)
        .expect("first PCM frame");
    assert_eq!(
        first_frame + trim.map_or(0, |info| info.leading_frames),
        emitted
    );
    let expected_duration = if media_end {
        crate::DecoderDuration::MediaEnd(Duration::from_secs(2))
    } else {
        crate::DecoderDuration::RawLength(Duration::from_secs(2))
    };
    assert_eq!(decoder.duration(), Some(expected_duration));
}

/// How a demuxer turns a container tick count into packet time.
#[derive(Clone, Copy, Debug)]
enum Clock {
    /// The tick time itself: up to half a tick off the PCM lattice.
    Tick,
    /// The fMP4 demuxer's clock: the time of the native sample a tick count
    /// stands for.
    Fmp4,
}

/// Packet times of a track whose container timescale differs from its sample
/// rate: each one is rounded to a whole tick, then read by `clock`.
fn tick_rounded_frames(
    rate: u32,
    timescale: u32,
    packet_frames: u64,
    packets: u64,
    clock: Clock,
) -> Vec<BoundaryFrame> {
    let init = Fmp4InitInfo {
        codec: AudioCodec::AacLc,
        config: CodecConfig::Aac(Vec::new()),
        gapless: None,
        channels: 2,
        sample_rate: rate,
        timescale: std::num::NonZeroU32::new(timescale).expect("container timescale"),
        track_id: 1,
    };
    let time_at = |ticks: u64| match clock {
        Clock::Tick => Duration::from_nanos(ticks * 1_000_000_000 / u64::from(timescale)),
        Clock::Fmp4 => init.time_at(ticks),
    };
    let ticks_at = |packet: u64| {
        (packet * packet_frames * u64::from(timescale) + u64::from(rate) / 2) / u64::from(rate)
    };
    (0..packets)
        .map(|packet| BoundaryFrame {
            pts: time_at(ticks_at(packet)),
            duration: time_at(ticks_at(packet + 1)) - time_at(ticks_at(packet)),
        })
        .collect()
}

/// Decodes one tick-rounded track from `seek`, as one decoder instance.
fn tick_rounded_chunks(
    zero_packet: &'static [u8],
    rate: u32,
    timescale: u32,
    packet_frames: u32,
    seek: Option<Duration>,
    clock: Clock,
) -> Vec<kithara_signal::AudioChunkInfo> {
    const PACKETS: u64 = 256;
    let spec = test_spec(rate);
    let mut track = track_with_rate(rate);
    track.packet_tick = Duration::from_secs(1) / timescale;
    let demuxer = BoundaryFrameDemuxer {
        track,
        frames: tick_rounded_frames(rate, timescale, u64::from(packet_frames), PACKETS, clock),
        held: zero_packet.to_vec(),
        idx: 0,
    };
    let codec = CountingCodec::new(
        vec![0.0; usize::try_from(packet_frames).expect("packet fits usize")],
        spec,
        packet_frames,
    );
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    if let Some(target) = seek {
        decoder.seek(target).expect("seek lands");
    }
    let mut chunks = Vec::new();
    while let DecoderChunkOutcome::Chunk(chunk) = decoder.next_chunk().expect("decoded PCM") {
        chunks.push(chunk.meta);
    }
    assert_eq!(
        decoder.timeline_gap_frames(),
        0,
        "tick rounding is not a gap"
    );
    chunks
}

fn assert_consecutive_chunks_join(chunks: &[kithara_signal::AudioChunkInfo]) -> usize {
    for [previous, chunk] in chunks.array_windows() {
        let span = previous.source_geometry().expect("previous geometry");
        let next = chunk.source_geometry().expect("next geometry");
        assert!(
            span.followed_by(next).is_some(),
            "chunk at frame {} ({:?}) does not continue the chunk at frame {} ({:?})",
            chunk.frame_offset,
            chunk.timestamp,
            previous.frame_offset,
            previous.timestamp,
        );
    }
    chunks.len().saturating_sub(1)
}

/// A variant switch hands the timeline to a second decoder instance: the
/// target variant, opened at `at` with its own packet layout on the same
/// container clock.
#[derive(Clone, Copy, Debug)]
struct Switch {
    packet_frames: u32,
    at: Duration,
}

#[kithara::test]
#[case::aac_44k_in_1k(44_100, 1_000, 1_024, None, None, Clock::Tick)]
#[case::flac_96k_in_90k(96_000, 90_000, 4_096, None, None, Clock::Tick)]
#[case::aac_44k_in_90k(44_100, 90_000, 1_024, None, None, Clock::Tick)]
#[case::aac_44k_in_90k_after_seek(
    44_100,
    90_000,
    1_024,
    Some(Duration::from_millis(1_234)),
    None,
    Clock::Tick
)]
#[case::aac_48k_in_90k(48_000, 90_000, 1_024, None, None, Clock::Tick)]
#[case::aac_48k_in_90k_after_seek(
    48_000,
    90_000,
    1_024,
    Some(Duration::from_millis(987)),
    None,
    Clock::Tick
)]
#[case::aac_22k_in_90k(22_050, 90_000, 1_024, None, None, Clock::Tick)]
#[case::mp3_44k_in_90k_after_seek(
    44_100,
    90_000,
    1_152,
    Some(Duration::from_millis(2_001)),
    None,
    Clock::Tick
)]
#[case::flac_44k_in_90k(44_100, 90_000, 4_096, None, None, Clock::Tick)]
#[case::opus_48k_in_48k(
    48_000,
    48_000,
    960,
    Some(Duration::from_millis(1_500)),
    None,
    Clock::Tick
)]
#[case::aac_switch_to_aac_44k_in_90k(
    44_100,
    90_000,
    1_024,
    Some(Duration::from_millis(1_234)),
    Some(Switch { packet_frames: 1_024, at: Duration::from_millis(2_000) }),
    Clock::Fmp4
)]
#[case::aac_switch_to_flac_44k_in_90k(
    44_100,
    90_000,
    1_024,
    Some(Duration::from_millis(1_234)),
    Some(Switch { packet_frames: 4_096, at: Duration::from_millis(2_000) }),
    Clock::Fmp4
)]
fn tick_rounded_packet_times_keep_chunks_on_one_source_timeline(
    zero_packet: &'static [u8],
    #[case] rate: u32,
    #[case] timescale: u32,
    #[case] packet_frames: u32,
    #[case] seek: Option<Duration>,
    #[case] switch: Option<Switch>,
    #[case] clock: Clock,
) {
    let chunks = tick_rounded_chunks(zero_packet, rate, timescale, packet_frames, seek, clock);
    let joined = assert_consecutive_chunks_join(&chunks);
    assert!(joined > 100, "only {joined} chunk joins were checked");
    let Some(switch) = switch else {
        return;
    };

    let target = tick_rounded_chunks(
        zero_packet,
        rate,
        timescale,
        switch.packet_frames,
        Some(switch.at),
        clock,
    );
    assert_consecutive_chunks_join(&target);
    let entry = target.first().expect("the target variant decodes PCM");
    let frame = entry.frame_offset;
    let source = chunks
        .iter()
        .find(|chunk| chunk.frame_offset < frame && frame <= chunk.frame_range().end)
        .expect("the source variant covers the switch frame");
    let head = source
        .source_geometry()
        .and_then(|span| span.for_output_range(0..frame - source.frame_offset))
        .expect("source geometry up to the switch frame");
    let entry_span = entry.source_geometry().expect("target geometry");
    assert!(
        head.followed_by(entry_span).is_some(),
        "the target variant at frame {frame} ({:?}) does not continue the source variant ({:?}, chunk at frame {})",
        entry.timestamp,
        source.timestamp,
        source.frame_offset,
    );
}

#[kithara::test]
#[case::behind(10_000_000, 0, 0)]
#[case::within_tick(10_000_000, 9_000_000, 0)]
#[case::one_tick(10_000_000, 10_000_000, 0)]
#[case::over_one_tick(10_000_000, 10_000_001, 10)]
#[case::fine_clock(1, 1_000_000, 1)]
#[case::exact_clock(0, 1_000_000, 1)]
#[case::subframe_lead(0, 1, 0)]
fn packet_clock_tick_bounds_timeline_gaps(
    zero_packet: &'static [u8],
    #[case] tick_nanos: u64,
    #[case] lead_nanos: u64,
    #[case] gap_frames: u64,
) {
    let spec = test_spec(1_000);
    let mut track = track_with_rate(1_000);
    track.packet_tick = Duration::from_nanos(tick_nanos);
    let origin = Duration::from_secs(2);
    let expected = origin + Duration::from_millis(1);
    let packet_time = expected + Duration::from_nanos(lead_nanos);
    let demuxer = BoundaryFrameDemuxer {
        track,
        frames: vec![
            BoundaryFrame {
                pts: origin,
                duration: Duration::from_millis(1),
            },
            BoundaryFrame {
                pts: packet_time,
                duration: Duration::from_millis(1),
            },
        ],
        held: zero_packet.to_vec(),
        idx: 0,
    };
    let codec = CountingCodec::new(vec![0.25], spec, 1);
    let mut decoder = ComposedDecoder::new(demuxer, codec, DecoderRuntime::for_test());
    let DecoderChunkOutcome::Chunk(first) = decoder.next_chunk().expect("first PCM") else {
        panic!("first chunk");
    };
    let DecoderChunkOutcome::Chunk(next) = decoder.next_chunk().expect("second PCM") else {
        panic!("second chunk");
    };
    assert_eq!(decoder.timeline_gap_frames(), gap_frames);
    if gap_frames == 0 {
        assert_consecutive_chunks_join(&[first.meta, next.meta]);
        assert_eq!(next.meta.timestamp, expected);
    } else {
        assert_eq!(next.meta.timestamp, packet_time);
        assert_eq!(
            next.meta.frame_offset,
            first.meta.frame_range().end + gap_frames
        );
    }
}
