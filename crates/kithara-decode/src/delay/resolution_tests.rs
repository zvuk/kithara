use std::{
    io::{Cursor, Read},
    num::NonZeroU32,
    ops::Range,
};

use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    time::Duration,
};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_stream::{
    AudioCodec, MediaInfo, OpenedReader, ReaderControl, ReaderProfile, StreamResult,
    VariantControl, VariantPromotion, VariantReaderPlan, VariantReaderTake, VariantTransition,
};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};

use super::*;
use crate::{
    DecodeError, DecodeResult, Decoder, DecoderChunkOutcome, DecoderSeekOutcome, DecoderTrackInfo,
};

struct TestDecoder {
    delay: EncoderDelay,
    codec: AudioCodec,
    samples: Option<Vec<f32>>,
    fail: bool,
    prepared: bool,
    on_set: Option<Box<dyn FnOnce(EncoderDelay) + Send>>,
}

impl TestDecoder {
    fn new(codec: AudioCodec, frames: usize, level: DelayLevel) -> Self {
        Self {
            codec,
            delay: EncoderDelay {
                frames: u64::try_from(frames).expect("delay frames"),
                sample_rate: NonZeroU32::new(48_000).expect("test rate"),
                level,
            },
            samples: Some(tests::head(frames, 500).samples),
            fail: false,
            prepared: true,
            on_set: None,
        }
    }
}

impl Decoder for TestDecoder {
    fn delay_profile(&self) -> Option<DelayProfile> {
        Some(DelayProfile {
            codec: self.codec,
            sample_rate: self.delay.sample_rate,
            decoder_frames: 0,
            rebase_frames: 0,
        })
    }

    fn duration(&self) -> Option<crate::DecoderDuration> {
        None
    }

    fn encoder_delay(&self) -> Option<EncoderDelay> {
        Some(self.delay)
    }

    fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        if self.fail {
            return Err(DecodeError::InvalidData {
                detail: "active source failed",
            });
        }
        let Some(samples) = self.samples.take() else {
            return Ok(DecoderChunkOutcome::Eof);
        };
        let spec = self.spec();
        let meta = AudioChunkInfo {
            spec,
            frames: u32::try_from(samples.len()).expect("head frames"),
            ..AudioChunkInfo::default()
        };
        Ok(DecoderChunkOutcome::Chunk(Box::new(AudioChunk::new(
            meta,
            sample_buffer(&pools(), &samples),
        ))))
    }

    fn prepared_encoder_delay(&self) -> Option<EncoderDelay> {
        (self.prepared && !self.fail).then_some(self.delay)
    }

    fn seek(&mut self, _: Duration) -> DecodeResult<DecoderSeekOutcome> {
        panic!("head acquisition must not seek the playing decoder")
    }

    fn set_encoder_delay(&mut self, delay: EncoderDelay) -> DecodeResult<()> {
        if let Some(on_set) = self.on_set.take() {
            on_set(delay);
        }
        self.delay = delay;
        Ok(())
    }

    fn spec(&self) -> AudioSpec {
        AudioSpec::mono(self.delay.sample_rate)
    }

    fn track_info(&self) -> DecoderTrackInfo {
        DecoderTrackInfo::default()
    }

    fn update_byte_len(&self, _: u64) {}
}

struct Candidates {
    info: Vec<MediaInfo>,
    opened: Mutex<Vec<(usize, Option<Duration>)>>,
    unavailable: Option<usize>,
}

impl Candidates {
    fn new(codecs: &[AudioCodec]) -> Self {
        Self {
            info: codecs
                .iter()
                .enumerate()
                .map(|(index, codec)| {
                    MediaInfo::builder()
                        .codec(*codec)
                        .variant_index(u32::try_from(index).expect("variant index"))
                        .build()
                })
                .collect(),
            opened: Mutex::new(Vec::new()),
            unavailable: None,
        }
    }
}

impl VariantControl for Candidates {
    fn abort_variant(&self, _: VariantTransition) -> bool {
        unreachable!()
    }

    fn bind_active_reader(&self, _: OpenedReader) -> OpenedReader {
        unreachable!()
    }

    fn delay_candidates(&self) -> Option<Vec<MediaInfo>> {
        Some(self.info.clone())
    }

    fn format_change_segment_range(&self) -> StreamResult<Range<u64>> {
        unreachable!()
    }

    fn open_inactive_reader(
        &self,
        index: usize,
        cancel: CancelToken,
        head_end: Option<Duration>,
    ) -> StreamResult<Option<OpenedReader>> {
        self.opened.lock().push((index, head_end));
        Ok((self.unavailable != Some(index)).then(|| {
            OpenedReader::new(
                Cursor::new(vec![u8::try_from(index).expect("test variant index")]),
                Some(1),
                None,
                None,
                ReaderControl::new(Some(cancel)),
                None,
            )
        }))
    }

    fn plan_variant_reader(&self, _: Option<Duration>) -> StreamResult<Option<VariantReaderPlan>> {
        unreachable!()
    }

    fn prepare_variant_reader(
        &self,
        _: VariantReaderPlan,
        _: ReaderProfile,
    ) -> StreamResult<Option<VariantTransition>> {
        unreachable!()
    }

    fn promote_variant(&self, _: VariantTransition) -> VariantPromotion {
        unreachable!()
    }

    fn take_prepared_variant_reader(
        &self,
        _: VariantTransition,
    ) -> StreamResult<VariantReaderTake> {
        unreachable!()
    }
}

fn input_variant(reader: OpenedReader) -> u8 {
    let mut index = [0];
    reader
        .into_inner()
        .read_exact(&mut index)
        .expect("candidate header");
    index[0]
}

fn profile() -> DelayLevel {
    DelayLevel::Profile {
        reason: DelayReason::NoAnchor,
    }
}

#[kithara::test]
#[case::complete(false)]
#[case::first_reader_unavailable(true)]
fn encoder_delay_complete_undeclared_headers_preserve_discovery_outcome(#[case] unavailable: bool) {
    let mut source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac, AudioCodec::AacLc]);
    if unavailable {
        source.unavailable = Some(1);
    }
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _info| {
                input_variant(reader);
                Ok(Box::new(TestDecoder::new(
                    AudioCodec::AacLc,
                    2_112,
                    profile(),
                )))
            },
        )
        .expect("profile resolution");
    let reason = if unavailable {
        DelayReason::DiscoveryIncomplete {
            variant: 1,
            cause: DiscoveryFailure::ReaderUnavailable,
        }
    } else {
        DelayReason::NoAnchor
    };
    assert_eq!(
        record.get(0).expect("settled").level,
        DelayLevel::Profile { reason }
    );
}

#[kithara::test]
fn encoder_delay_settled_non_anchors_are_not_reopened() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::AacLc, AudioCodec::AacLc]);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let record = EncoderDelays::default();
    for (index, level) in [(1, profile()), (2, DelayLevel::Measured { anchor: 3 })] {
        record.settle(
            index,
            EncoderDelay {
                frames: 2_112,
                sample_rate: playing.spec().sample_rate,
                level,
            },
        );
    }
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_, _| panic!("settled non-anchor must not be reopened"),
        )
        .expect("profile resolution");
    assert!(source.opened.lock().is_empty());
    assert_eq!(record.get(0).expect("settled").level, profile());
}

#[kithara::test]
#[case::pending(true, false)]
#[case::settled(false, true)]
#[case::parsed(false, false)]
fn encoder_delay_complete_candidate_does_not_inherit_another_variants_failure(
    #[case] pending: bool,
    #[case] settled: bool,
) {
    let source = Candidates::new(&[AudioCodec::AacLc; 3]);
    let mut playing = TestDecoder::new(AudioCodec::AacLc, 2_112, profile());
    let record = EncoderDelays::default();
    let reason = DelayReason::DiscoveryIncomplete {
        variant: 2,
        cause: DiscoveryFailure::ReaderUnavailable,
    };
    let inherited = DelayLevel::Profile { reason };
    if pending {
        record.defer_profile(1, reason);
    }
    if settled {
        record.settle(
            1,
            EncoderDelay {
                level: inherited,
                ..playing.delay
            },
        );
    }
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _| {
                Ok(Box::new(TestDecoder::new(
                    AudioCodec::AacLc,
                    2_112,
                    if input_variant(reader) == 1 {
                        inherited
                    } else {
                        profile()
                    },
                )))
            },
        )
        .expect("complete candidate discovery");
    assert_eq!(record.get(0).expect("playing resolution").level, profile());
}

#[kithara::test]
#[case::unprepared(false)]
#[case::prepared(true)]
fn encoder_delay_preparation_reapplies_the_settled_track_decision(#[case] prepared: bool) {
    let record = EncoderDelays::default();
    let mut decoder = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    decoder.prepared = prepared;
    let saved = EncoderDelay {
        frames: 4_224,
        level: DelayLevel::Measured { anchor: 1 },
        ..decoder.delay
    };
    record.settle(0, saved);
    assert!(
        record
            .settle_prepared(&mut decoder, 0)
            .expect("apply saved delay")
    );
    assert_eq!(decoder.encoder_delay(), Some(saved));
    assert!(
        !record
            .settle_prepared(&mut decoder, 0)
            .expect("already applied")
    );
    decoder.delay = EncoderDelay {
        frames: 2_112,
        level: profile(),
        ..saved
    };
    assert!(
        record
            .settle_prepared(&mut decoder, 0)
            .expect("restore after preparation")
    );
    assert_eq!(decoder.encoder_delay(), Some(saved));
    assert_eq!(record.get(0), Some(saved));
}

#[kithara::test]
fn encoder_delay_concurrent_settlement_and_projection_use_one_decision() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac]);
    let record = Arc::new(EncoderDelays::default());
    let competing = Arc::clone(&record);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    playing.on_set = Some(Box::new(move |incoming| {
        competing.settle(
            0,
            EncoderDelay {
                frames: 6_144,
                level: profile(),
                ..incoming
            },
        );
    }));
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _info| {
                assert!(record.get(0).is_none(), "I/O can reenter record lookup");
                Ok(Box::new(if input_variant(reader) == 1 {
                    TestDecoder::new(AudioCodec::Flac, 0, DelayLevel::Lossless)
                } else {
                    TestDecoder::new(AudioCodec::AacHeV2, 4_224, profile())
                }))
            },
        )
        .expect("measurement");
    assert_eq!(record.get(0), Some(playing.delay));
    assert_eq!(playing.delay.frames, 4_224);
}

#[kithara::test]
fn encoder_delay_declared_ladder_opens_no_comparison_reader() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac]);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 4_224, DelayLevel::Declared);
    let record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_, _| panic!("declared delay must not acquire extra input"),
        )
        .expect("declared resolution");
    assert_eq!(record.get(0).expect("settled").frames, 4_224);
    assert!(source.opened.lock().is_empty());
}

#[kithara::test]
#[case::signal(false, false)]
#[case::silent(true, false)]
#[case::over_bound(false, true)]
fn encoder_delay_selected_heads_resolve_once(#[case] silent: bool, #[case] over_bound: bool) {
    let codec = if over_bound {
        AudioCodec::AacLc
    } else {
        AudioCodec::AacHeV2
    };
    let bound = if over_bound { 2_112 } else { 6_144 };
    let source = Candidates::new(&[codec, AudioCodec::AacLc, AudioCodec::Flac]);
    let mut playing = TestDecoder::new(codec, bound, profile());
    let record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _info| {
                let index = input_variant(reader);
                let mut decoder = if index == 2 {
                    TestDecoder::new(AudioCodec::Flac, 0, DelayLevel::Lossless)
                } else {
                    TestDecoder::new(codec, if over_bound { 3_000 } else { 4_224 }, profile())
                };
                if silent {
                    decoder.samples.as_mut().expect("head").fill(0.0);
                }
                Ok(Box::new(decoder))
            },
        )
        .expect("resolved comparison");
    assert_eq!(
        *source.opened.lock(),
        [
            (2, None),
            (2, Some(Duration::from_secs(3))),
            (0, Some(Duration::from_secs(3)))
        ],
        "only the verified anchor and playing variant acquire PCM head windows"
    );
    let expected = if silent {
        DelayLevel::Profile {
            reason: DelayReason::SilentHead,
        }
    } else if over_bound {
        DelayLevel::Profile {
            reason: DelayReason::OutsideBound,
        }
    } else {
        DelayLevel::Measured { anchor: 2 }
    };
    assert_eq!(playing.delay.level, expected);
    assert_eq!(
        playing.delay.frames,
        if silent || over_bound {
            u64::try_from(bound).expect("profile bound")
        } else {
            4_224
        }
    );
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_, _| panic!("seek/recreate must reuse settled delay"),
        )
        .expect("cached decision");
    assert_eq!(
        *source.opened.lock(),
        [
            (2, None),
            (2, Some(Duration::from_secs(3))),
            (0, Some(Duration::from_secs(3)))
        ]
    );
}

#[kithara::test]
fn encoder_delay_incomplete_discovery_records_reason_without_asserting_absence() {
    let mut source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac]);
    source.unavailable = Some(1);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_, _| unreachable!(),
        )
        .expect("profile with incomplete discovery");
    let settled = record.get(0).expect("record");
    assert_eq!(settled.frames, 6_144);
    assert_eq!(
        settled.level,
        DelayLevel::Profile {
            reason: DelayReason::DiscoveryIncomplete {
                variant: 1,
                cause: DiscoveryFailure::ReaderUnavailable
            }
        }
    );
    source.unavailable = None;
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_, _| panic!("later metadata cannot move content zero"),
        )
        .expect("stable resolution");
    assert_eq!(record.get(0), Some(settled));
}

#[kithara::test]
#[case::declared(false)]
#[case::lossless(true)]
fn encoder_delay_reuses_cached_anchor_evidence(#[case] lossless: bool) {
    let mut source = Candidates::new(&[
        AudioCodec::AacHeV2,
        AudioCodec::AacLc,
        if lossless {
            AudioCodec::Flac
        } else {
            AudioCodec::AacLc
        },
    ]);
    let anchor = if lossless { 2 } else { 1 };
    if lossless {
        source.info[anchor].codec = None;
    }
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let cached = EncoderDelay {
        frames: if lossless { 0 } else { 1_024 },
        sample_rate: playing.spec().sample_rate,
        level: if lossless {
            DelayLevel::Lossless
        } else {
            DelayLevel::Declared
        },
    };
    let record = EncoderDelays::default();
    record.settle(anchor, cached);
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _info| {
                let mut decoder = match input_variant(reader) {
                    0 => TestDecoder::new(AudioCodec::AacHeV2, 4_224, profile()),
                    1 => TestDecoder::new(AudioCodec::AacLc, 1_024, DelayLevel::Declared),
                    2 => TestDecoder::new(AudioCodec::Flac, 0, DelayLevel::Lossless),
                    _ => unreachable!(),
                };
                if decoder.codec == AudioCodec::AacLc {
                    decoder.delay.frames = 2_048;
                }
                Ok(Box::new(decoder))
            },
        )
        .expect("cached anchor comparison");
    assert_eq!(
        *source.opened.lock(),
        [
            (anchor, Some(Duration::from_secs(3))),
            (0, Some(Duration::from_secs(3)))
        ]
    );
    let settled = record.get(0).expect("measured delay");
    assert_eq!(settled.frames, 4_224);
    assert_eq!(settled.level, DelayLevel::Measured { anchor });
    assert_eq!(record.get(anchor), Some(cached));
}

#[kithara::test]
fn encoder_delay_cold_declared_anchor_stops_sequential_discovery() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::AacLc, AudioCodec::AacLc]);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader, _info| {
                Ok(Box::new(if input_variant(reader) == 1 {
                    TestDecoder::new(AudioCodec::AacLc, 1_024, DelayLevel::Declared)
                } else {
                    TestDecoder::new(AudioCodec::AacHeV2, 4_224, profile())
                }))
            },
        )
        .expect("cold declared anchor");
    assert_eq!(
        *source.opened.lock(),
        [
            (1, None),
            (1, Some(Duration::from_secs(3))),
            (0, Some(Duration::from_secs(3)))
        ]
    );
    assert_eq!(record.get(0).expect("measurement").frames, 4_224);
}

#[kithara::test]
fn encoder_delay_propagates_active_failure_and_cancellation() {
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    playing.fail = true;
    let record = EncoderDelays::default();
    assert!(
        record
            .resolve(
                &mut playing,
                0,
                None,
                &ReaderControl::new(None),
                |_, _| unreachable!()
            )
            .is_ok()
    );
    assert!(playing.next_chunk().is_err());
    assert_eq!(record.get(0), None);
    playing.fail = false;
    let control = ReaderControl::new(None);
    control.cancel_token().cancel();
    assert!(
        record
            .resolve(&mut playing, 0, None, &control, |_, _| unreachable!())
            .is_err()
    );
    assert_eq!(record.get(0), None);
}

#[kithara::test]
fn encoder_delay_pending_playing_header_is_not_reopened_on_variant_change() {
    let mut source = Candidates::new(&[AudioCodec::AacLc, AudioCodec::AacLc]);
    let control = ReaderControl::new(None);
    let record = EncoderDelays::default();
    let profile = DelayLevel::Profile {
        reason: DelayReason::NoAnchor,
    };
    let mut first = TestDecoder::new(AudioCodec::AacLc, 2_112, profile);
    first.prepared = false;
    record
        .resolve(&mut first, 0, Some(&source), &control, |_, _| {
            Ok(Box::new(TestDecoder::new(
                AudioCodec::AacLc,
                2_112,
                profile,
            )))
        })
        .expect("inspect the original complete headers without PCM");
    assert!(record.get(0).is_none(), "original PCM is still unavailable");
    assert_eq!(*source.opened.lock(), [(1, None)]);
    source.unavailable = Some(0);
    let mut next = TestDecoder::new(AudioCodec::AacLc, 2_112, profile);
    record
        .resolve(&mut next, 1, Some(&source), &control, |_, _| {
            panic!("a verified undeclared header must not be reopened")
        })
        .expect("switch without waiting for the stalled original input");
    assert_eq!(record.get(1).expect("settled next profile").level, profile);
    assert_eq!(*source.opened.lock(), [(1, None)]);
}

#[kithara::test]
fn encoder_delay_cancellation_during_final_header_does_not_choose_a_profile() {
    let source = Candidates::new(&[AudioCodec::AacLc, AudioCodec::AacLc]);
    let control = ReaderControl::new(None);
    let record = EncoderDelays::default();
    let mut playing = TestDecoder::new(AudioCodec::AacLc, 2_112, profile());
    let result = record.resolve(&mut playing, 0, Some(&source), &control, |_, _| {
        control.cancel();
        Ok(Box::new(TestDecoder::new(
            AudioCodec::AacLc,
            2_112,
            profile(),
        )))
    });
    assert!(
        matches!(result, Err(DecodeError::Io { source }) if source.kind() == std::io::ErrorKind::Interrupted)
    );
    assert!(record.get(0).is_none());
    assert!(record.pending_profile(0).is_none());
}
