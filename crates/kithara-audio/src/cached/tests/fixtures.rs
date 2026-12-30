use std::num::{NonZeroU32, NonZeroU128, NonZeroUsize};

use kithara_abr::{Abr, AbrController, AbrHandle, AbrMode, AbrSettings, AbrState, VariantIndex};
use kithara_audio_cache::{AudioCache, AudioCacheConfig, TrackScope};
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::EventBus;
use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::Duration};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_stream::{NotReadyCause, PendingReason as StreamPending, PlayheadState, PlayheadWrite};

use crate::{
    Audio, AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioReadError, AudioSession,
    AudioSource, CachedAudioReader, ChunkOutcome, DecoderBackend, DecoderChangeCause, DecoderEvent,
    Fetch, PendingReason, ReadBuffer, ReadOutcome, SeekOutcome, SourceDiscontinuity, SourceRead,
    SourceSpan, TrackStep, test_pools,
};
pub(super) const PAGE: usize = 64;
pub(super) const BYTES: usize = PAGE * 2 * size_of::<f32>();
type Cached<R = Decoder> = CachedAudioReader<R, test_pools::TestPools>;
pub(super) struct Decoder {
    pub(super) bus: EventBus,
    pub(super) metadata: TrackMetadata,
    pub(super) spec: AudioSpec,
    pub(super) calls: usize,
    pub(super) seeks: usize,
    pub(super) cursor: usize,
    pub(super) end: usize,
    pub(super) mapping: Option<SourceSpan>,
    pub(super) revision: u64,
    pub(super) switch: bool,
    pub(super) event_variant: Option<u32>,
    pub(super) fail_after_prefix: bool,
    pub(super) pending: bool,
    pub(super) landing: Option<usize>,
    pub(super) coarse_back: usize,
    pub(super) overshoot: usize,
    pub(super) fail_reads: bool,
    pub(super) fail_seeks: bool,
    pub(super) offset: f32,
    pub(super) abr: Option<AbrHandle>,
}
impl Default for Decoder {
    fn default() -> Self {
        Self {
            bus: EventBus::default(),
            metadata: TrackMetadata::default(),
            spec: AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate")),
            calls: 0,
            seeks: 0,
            cursor: 0,
            end: 16 * PAGE + 3,
            mapping: None,
            revision: 0,
            switch: false,
            event_variant: Some(1),
            fail_after_prefix: false,
            pending: false,
            landing: None,
            coarse_back: 0,
            overshoot: 0,
            fail_reads: false,
            fail_seeks: false,
            offset: 0.0,
            abr: None,
        }
    }
}
pub(super) fn time(spec: AudioSpec, n: usize) -> Duration {
    spec.duration_for(u64::try_from(n).unwrap()).unwrap()
}
pub(super) fn decoder_change(spec: AudioSpec, cause: DecoderChangeCause) -> DecoderEvent {
    let (sample_rate, channels) = (spec.sample_rate.get(), spec.channels());
    DecoderEvent::DecoderChanged {
        backend: DecoderBackend::Symphonia,
        codec: None,
        container: None,
        sample_rate,
        channels,
        bit_depth: None,
        bitrate: None,
        cause,
        variant: Some(7),
        base_offset: 0,
        duration: None,
        gapless: None,
    }
}
struct TestAbr {
    state: Arc<AbrState>,
    cancel: CancelToken,
}
impl Abr for TestAbr {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
    fn state(&self) -> Option<Arc<AbrState>> {
        Some(self.state.clone())
    }
}
const READ_ERR: DecodeError = DecodeError::InvalidData { detail: "read" };
const SEEK_ERR: DecodeError = DecodeError::SeekFailed { detail: "seek" };
pub(super) fn abr_handle(variant: usize, cancel: CancelToken) -> AbrHandle {
    let state = Arc::new(AbrState::new(AbrMode::Manual(VariantIndex::new(variant))));
    let peer: Arc<dyn Abr> = Arc::new(TestAbr {
        state,
        cancel: cancel.clone(),
    });
    AbrController::new(AbrSettings::builder().cancel(cancel).build()).register(&peer)
}
impl AudioSession for Decoder {
    fn abr_handle(&self) -> Option<AbrHandle> {
        self.abr.clone()
    }
    fn duration(&self) -> Option<Duration> {
        None
    }
    fn event_bus(&self) -> &EventBus {
        &self.bus
    }
    fn metadata(&self) -> &TrackMetadata {
        &self.metadata
    }
    fn source_discontinuity(&self) -> Option<SourceDiscontinuity> {
        Some(SourceDiscontinuity::new(self.revision, self.spec))
    }
}
impl AudioRead for Decoder {
    fn position(&self) -> Duration {
        let Some(mapping) = self.mapping else {
            return time(self.spec, self.cursor);
        };
        if self.cursor == 0 && self.seeks == 0 {
            return Duration::ZERO;
        }
        let frame = u64::try_from(self.cursor).expect("cursor");
        mapping.position_at(frame).expect("mapped position")
    }
    fn read(&mut self, buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError> {
        self.calls += 1;
        let reason = PendingReason::Buffering;
        if std::mem::take(&mut self.pending) {
            return Ok(ReadOutcome::Pending {
                reason,
                position: self.position(),
            });
        }
        self.cursor = self.landing.take().unwrap_or(self.cursor);
        if self.fail_reads {
            return Err(READ_ERR.into());
        }
        if std::mem::replace(&mut self.switch, false) {
            let ev = AudioEvent::DecoderReady {
                base_offset: 0,
                variant: self.event_variant,
            };
            self.bus.publish(ev);
        }
        let chs = usize::from(self.spec.channels());
        let frames = (buf.len() / chs).min(self.end.saturating_sub(self.cursor));
        let Some(count) = NonZeroUsize::new(frames * chs) else {
            return Ok(ReadOutcome::Eof {
                position: self.position(),
            });
        };
        let start = u64::try_from(self.cursor).unwrap();
        for frame in buf.chunks_exact_mut(chs).take(frames) {
            let val = f32::from(u16::try_from(self.cursor).unwrap()) + self.offset;
            for (ch, s) in frame.iter_mut().enumerate() {
                *s = if ch.is_multiple_of(2) { val } else { -val };
            }
            self.cursor += 1;
        }
        let n = u64::try_from(frames).unwrap();
        let source_span = self.mapping.map_or_else(
            || SourceSpan::new(start, start + n, self.spec.sample_rate, n),
            |m| m.for_output_range(start..start + n),
        );
        if std::mem::take(&mut self.fail_after_prefix) {
            let failure = crate::TrackFailureKind::ChannelClosed;
            self.bus.publish(AudioEvent::TrackFailed { failure });
        }
        Ok(ReadOutcome::Frames {
            count,
            source_span,
            position: self.position(),
        })
    }
    fn read_planar<'a>(
        &mut self,
        _: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError> {
        panic!("cached planar read reached the decoder")
    }
    fn spec(&self) -> AudioSpec {
        self.spec
    }
}
impl AudioControl for Decoder {
    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seeks += 1;
        if self.fail_seeks {
            return Err(SEEK_ERR.into());
        }
        let n = usize::try_from(self.spec.frame_at(target).unwrap()).unwrap();
        let n = n.saturating_sub(self.coarse_back) + self.overshoot;
        let cursor = self.mapping.map_or(n, |m| {
            let inv = m.source_inverse(0).unwrap();
            let num = u128::try_from(n).unwrap() * u128::from(m.sample_rate().get());
            let out = inv.output_at((num, NonZeroU128::from(self.spec.sample_rate)));
            out.map_or(0, |(n, d)| usize::try_from(n / d.get()).unwrap())
        });
        self.landing = self.pending.then_some(cursor);
        if self.pending {
            let reason = StreamPending::NotReady(NotReadyCause::OperationPending);
            return Ok(SeekOutcome::Pending { target, reason });
        }
        self.cursor = cursor;
        Ok(SeekOutcome::Landed {
            target,
            landed_at: self.position(),
        })
    }
    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        self.spec = self.spec.with_sample_rate(rate);
    }
}
#[derive(Default)]
pub(super) struct Chunked {
    pub(super) decoder: Decoder,
    pub(super) last_packet: Option<AudioChunkInfo>,
    pub(super) restart_lane: bool,
    pub(super) reported: Option<SourceDiscontinuity>,
    pub(super) variant: Option<usize>,
}
pub(super) fn identified(abr: Option<&CancelScope>, offset: f32) -> Chunked {
    let abr = abr.map(|s| abr_handle(7, s.token()));
    let decoder = Decoder {
        abr,
        offset,
        ..Decoder::default()
    };
    let reported = Some(SourceDiscontinuity::new(0, decoder.spec));
    Chunked {
        decoder,
        reported,
        variant: Some(7),
        ..Chunked::default()
    }
}
impl AudioSession for Chunked {
    fn source_discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.reported
    }
    delegate::delegate! {
        to self.decoder {
            fn abr_handle(&self) -> Option<AbrHandle>;
            fn duration(&self) -> Option<Duration>;
            fn event_bus(&self) -> &EventBus;
            fn metadata(&self) -> &TrackMetadata;
        }
    }
}
impl AudioControl for Chunked {
    delegate::delegate! {
        to self.decoder {
            fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError>;
            fn set_host_sample_rate(&mut self, rate: NonZeroU32);
        }
    }
}
impl AudioRead for Chunked {
    fn current_packet(&self) -> Option<AudioChunkInfo> {
        self.last_packet.filter(|m| {
            (m.spec, m.source_revision, m.variant_index)
                == (self.spec(), self.decoder.revision, self.variant)
        })
    }
    fn next_chunk(&mut self) -> Result<ChunkOutcome, AudioReadError> {
        let mut data = [0.; 6];
        let (read, packet) = self.read_with_source(ReadBuffer::Interleaved(&mut data))?;
        Ok(match read {
            ReadOutcome::Frames { count, .. } => {
                let samples = test_pools::sample_buffer(&test_pools::pools(), &data[..count.get()]);
                ChunkOutcome::Chunk(Box::new(AudioChunk::new(packet.unwrap().0, samples)))
            }
            ReadOutcome::Eof { position } => ChunkOutcome::Eof { position },
            ReadOutcome::Pending { position, reason } => ChunkOutcome::Pending { position, reason },
        })
    }
    fn read_with_source<'a>(
        &mut self,
        out: ReadBuffer<'a, 'a>,
    ) -> Result<SourceRead, AudioReadError> {
        let (timestamp, frame_offset) =
            (self.position(), u64::try_from(self.decoder.cursor).unwrap());
        let (result, _) = self.decoder.read_with_source(out)?;
        let ReadOutcome::Frames {
            count,
            position: end_timestamp,
            source_span,
        } = result
        else {
            return Ok((result, None));
        };
        let frames = u32::try_from(count.get() / 2).unwrap();
        let lane_frame = if self.restart_lane { 0 } else { frame_offset };
        let info = AudioChunkInfo {
            frame_offset,
            spec: self.spec(),
            source_span,
            timestamp,
            end_timestamp,
            frames,
            lane_frame,
            source_revision: self.decoder.revision,
            variant_index: self.variant,
            ..AudioChunkInfo::default()
        };
        self.last_packet = Some(info);
        Ok((result, Some((info, 0))))
    }
    fn supports_chunks(&self) -> bool {
        true
    }
    delegate::delegate! {
        to self.decoder {
            fn position(&self) -> Duration;
            fn read(&mut self, data: &mut [f32]) -> Result<ReadOutcome, AudioReadError>;
            fn read_planar<'a>(&mut self, output: &'a mut [&'a mut [f32]]) -> Result<ReadOutcome, AudioReadError>;
            fn spec(&self) -> AudioSpec;
        }
    }
}
struct Deferred {
    inner: Chunked,
    playhead: Arc<PlayheadState>,
    report: bool,
}
impl AudioSource for Deferred {
    type Chunk = AudioChunk;
    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.report
            .then(|| SourceDiscontinuity::new(0, self.inner.spec()))
    }
    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        Some(self.inner.spec().sample_rate)
    }
    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let outcome = self.inner.seek(target)?;
        self.playhead.set_position(self.inner.position());
        Ok(outcome)
    }
    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        self.inner.set_host_sample_rate(rate);
    }
    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        let ChunkOutcome::Chunk(chunk) = self.inner.next_chunk().unwrap() else {
            panic!()
        };
        TrackStep::Produced(Fetch::data(*chunk))
    }
}
pub(super) fn deferred(
    scope: &CancelScope,
    report: bool,
    coarse_back: usize,
    overshoot: usize,
) -> (Audio<()>, AbrHandle) {
    let (playhead, abr) = (Arc::new(PlayheadState::new()), abr_handle(1, scope.token()));
    let decoder = Decoder {
        coarse_back,
        overshoot,
        ..Decoder::default()
    };
    let spec = decoder.spec;
    let inner = Chunked {
        decoder,
        ..Chunked::default()
    };
    let src = Deferred {
        inner,
        playhead: playhead.clone(),
        report,
    };
    let audio = Audio::with_source(src, spec, playhead, Some(abr.clone()), &scope.token());
    (audio, abr)
}
pub(super) fn cache(scope: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let pools = test_pools::pools_with_budget(6 * BYTES);
    AudioCache::try_new::<f32>(
        AudioCacheConfig::new(6 * BYTES, PAGE),
        pools,
        &scope.token(),
    )
    .unwrap()
}
pub(super) fn wrap<R: crate::AudioReader>(
    cache: AudioCache<test_pools::TestPools>,
    source: R,
) -> Cached<R> {
    cache.wrap_reader(source, TrackScope::new(1)).unwrap()
}
pub(super) fn setup() -> (CancelScope, Cached) {
    let scope = CancelScope::new(None);
    let r = wrap(cache(&scope), Decoder::default());
    (scope, r)
}
pub(super) fn drain(reader: &mut impl AudioRead, pages: usize) {
    for _ in 0..pages {
        let read = reader.read(&mut [0.; PAGE * 2]).unwrap();
        assert!(matches!(read, ReadOutcome::Frames { count, .. } if count.get() == PAGE * 2));
    }
}
pub(super) fn assert_failed(r: &mut Cached) {
    assert!(r.read(&mut [0.; 4]).is_err() && r.seek(Duration::ZERO).is_err());
    assert!(r.read_reverse_planar(8, &mut [&mut [0.; 4]]).is_err());
    assert!(r.next_chunk().is_err() && r.pin_window(0..1).is_err());
}
