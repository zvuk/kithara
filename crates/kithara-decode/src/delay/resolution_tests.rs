use std::{
    io::{Cursor, Read},
    num::NonZeroU32,
    ops::Range,
};

use kithara_platform::{sync::Mutex, time::Duration};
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
        }
    }
}

impl Decoder for TestDecoder {
    fn update_byte_len(&self, _: u64) {}
    fn encoder_delay(&self) -> Option<EncoderDelay> {
        Some(self.delay)
    }
    fn delay_profile(&self) -> Option<DelayProfile> {
        Some(DelayProfile {
            codec: self.codec,
            sample_rate: self.delay.sample_rate,
            decoder_frames: 0,
        })
    }
    fn set_encoder_delay(&mut self, delay: EncoderDelay) -> DecodeResult<()> {
        self.delay = delay;
        Ok(())
    }
    fn prepare_encoder_delay(&mut self) -> DecodeResult<()> {
        if self.fail {
            return Err(DecodeError::InvalidData {
                detail: "active source failed",
            });
        }
        Ok(())
    }
    fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome> {
        self.prepare_encoder_delay()?;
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
    fn spec(&self) -> AudioSpec {
        AudioSpec::new(1, self.delay.sample_rate)
    }
    fn track_info(&self) -> DecoderTrackInfo {
        DecoderTrackInfo::default()
    }
    fn duration(&self) -> Option<crate::DecoderDuration> {
        None
    }
    fn seek(&mut self, _: Duration) -> DecodeResult<DecoderSeekOutcome> {
        panic!("head acquisition must not seek the playing decoder")
    }
}

struct Candidates {
    info: Vec<MediaInfo>,
    opened: Mutex<Vec<usize>>,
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
    fn delay_candidates(&self) -> Option<Vec<MediaInfo>> {
        Some(self.info.clone())
    }
    fn open_inactive_reader(&self, index: usize) -> StreamResult<Option<OpenedReader>> {
        self.opened.lock().push(index);
        Ok((self.unavailable != Some(index)).then(|| {
            OpenedReader::new(
                Cursor::new(vec![u8::try_from(index).expect("test variant index")]),
                Some(1),
                None,
                None,
                ReaderControl::new(None),
                None,
            )
        }))
    }
    fn bind_active_reader(&self, _: OpenedReader) -> OpenedReader {
        unreachable!()
    }
    fn abort_variant(&self, _: VariantTransition) -> bool {
        unreachable!()
    }
    fn format_change_segment_range(&self) -> StreamResult<Range<u64>> {
        unreachable!()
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
fn encoder_delay_declared_ladder_opens_no_comparison_reader() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac]);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 4_224, DelayLevel::Declared);
    let mut record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_| panic!("declared delay must not acquire extra input"),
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
    let mut record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader| {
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
        [2, 0],
        "only the verified lossless anchor and playing head are acquired"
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
            |_| panic!("seek/recreate must reuse settled delay"),
        )
        .expect("cached decision");
    assert_eq!(*source.opened.lock(), [2, 0]);
}

#[kithara::test]
fn encoder_delay_incomplete_discovery_records_reason_without_asserting_absence() {
    let mut source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::Flac]);
    source.unavailable = Some(1);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let mut record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |_| unreachable!(),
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
            |_| panic!("later metadata cannot move content zero"),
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
    let mut record = EncoderDelays::default();
    record.settle(anchor, cached);
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader| {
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
    assert_eq!(*source.opened.lock(), [anchor, 0]);
    let settled = record.get(0).expect("measured delay");
    assert_eq!(settled.frames, 4_224);
    assert_eq!(settled.level, DelayLevel::Measured { anchor });
    assert_eq!(record.get(anchor), Some(cached));
}

#[kithara::test]
fn encoder_delay_cold_declared_anchor_stops_sequential_discovery() {
    let source = Candidates::new(&[AudioCodec::AacHeV2, AudioCodec::AacLc, AudioCodec::AacLc]);
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    let mut record = EncoderDelays::default();
    record
        .resolve(
            &mut playing,
            0,
            Some(&source),
            &ReaderControl::new(None),
            |reader| {
                Ok(Box::new(if input_variant(reader) == 1 {
                    TestDecoder::new(AudioCodec::AacLc, 1_024, DelayLevel::Declared)
                } else {
                    TestDecoder::new(AudioCodec::AacHeV2, 4_224, profile())
                }))
            },
        )
        .expect("cold declared anchor");
    assert_eq!(*source.opened.lock(), [1, 0]);
    assert_eq!(record.get(0).expect("measurement").frames, 4_224);
}

#[kithara::test]
fn encoder_delay_propagates_active_failure_and_cancellation() {
    let mut playing = TestDecoder::new(AudioCodec::AacHeV2, 6_144, profile());
    playing.fail = true;
    let mut record = EncoderDelays::default();
    assert!(
        record
            .resolve(
                &mut playing,
                0,
                None,
                &ReaderControl::new(None),
                |_| unreachable!()
            )
            .is_err()
    );
    assert_eq!(record.get(0), None);
    playing.fail = false;
    let control = ReaderControl::new(None);
    control.cancel_token().cancel();
    assert!(
        record
            .resolve(&mut playing, 0, None, &control, |_| unreachable!())
            .is_err()
    );
    assert_eq!(record.get(0), None);
}
