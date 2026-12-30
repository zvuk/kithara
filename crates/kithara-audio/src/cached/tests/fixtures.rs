use std::num::{NonZeroU32, NonZeroU128, NonZeroUsize};

use kithara_abr::{Abr, AbrController, AbrHandle, AbrMode, AbrSettings, AbrState, VariantIndex};
use kithara_audio_cache::{AudioCache, AudioCacheConfig, TrackScope};
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::EventBus;
use kithara_platform::{CancelScope, CancelToken, sync::Arc, time::Duration};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_stream::{NotReadyCause, PendingReason as StreamPending, PlayheadState, PlayheadWrite};

use crate::{
    Audio, AudioCacheExt, AudioControl, AudioEvent, AudioRead, AudioReadError, AudioReader,
    AudioSession, AudioSource, CachedAudioReader, ChunkOutcome, DecoderBackend, DecoderChangeCause,
    DecoderEvent, Fetch, PendingReason, ReadBuffer, ReadOutcome, SeekOutcome, SourceDiscontinuity,
    SourceRead, SourceSpan, TrackStep, test_pools,
};
pub(super) const PAGE: usize = 64;
pub(super) const BYTES: usize = PAGE * 2 * size_of::<f32>();
pub(super) type Cached<R = Decoder> = CachedAudioReader<R, test_pools::TestPools>;
type ReadRes<T = ReadOutcome> = Result<T, AudioReadError>;
type DefSetup = (CancelScope, Cached<Audio<()>>, AbrHandle);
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
impl Decoder {
    pub(super) fn with(end: usize, revision: u64, offset: f32, abr: Option<AbrHandle>) -> Self {
        Self {
            end,
            revision,
            offset,
            abr,
            ..Self::default()
        }
    }
}
pub(super) fn time(spec: AudioSpec, n: usize) -> Duration {
    spec.duration_for(u64::try_from(n).unwrap()).unwrap()
}
pub(super) fn decoder_change(spec: AudioSpec, cause: DecoderChangeCause) -> DecoderEvent {
    let (sample_rate, channels) = (spec.sample_rate.get(), spec.channels());
    DecoderEvent::DecoderChanged {
        sample_rate,
        channels,
        cause,
        backend: DecoderBackend::Symphonia,
        codec: None,
        container: None,
        bit_depth: None,
        bitrate: None,
        variant: Some(7),
        base_offset: 0,
        duration: None,
        gapless: None,
    }
}
struct TestAbr(Arc<AbrState>, CancelToken);
impl Abr for TestAbr {
    fn cancel(&self) -> CancelToken {
        self.1.clone()
    }
    fn state(&self) -> Option<Arc<AbrState>> {
        Some(self.0.clone())
    }
}
const READ_ERR: DecodeError = DecodeError::InvalidData { detail: "read" };
const SEEK_ERR: DecodeError = DecodeError::SeekFailed { detail: "seek" };
pub(super) fn abr_handle(v: usize, tok: CancelToken) -> AbrHandle {
    let st = Arc::new(AbrState::new(AbrMode::Manual(VariantIndex::new(v))));
    let peer: Arc<dyn Abr> = Arc::new(TestAbr(st, tok.clone()));
    AbrController::new(AbrSettings::builder().cancel(tok).build()).register(&peer)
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
        let Some(m) = self.mapping else {
            return time(self.spec, self.cursor);
        };
        if self.cursor == 0 && self.seeks == 0 {
            return Duration::ZERO;
        }
        m.position_at(u64::try_from(self.cursor).unwrap()).unwrap()
    }
    fn read(&mut self, buf: &mut [f32]) -> ReadRes {
        self.calls += 1;
        if std::mem::take(&mut self.pending) {
            let (position, reason) = (self.position(), PendingReason::Buffering);
            return Ok(ReadOutcome::Pending { position, reason });
        }
        self.cursor = self.landing.take().unwrap_or(self.cursor);
        if self.fail_reads {
            return Err(READ_ERR.into());
        }
        if std::mem::take(&mut self.switch) {
            let variant = self.event_variant;
            self.bus.publish(AudioEvent::DecoderReady {
                variant,
                base_offset: 0,
            });
        }
        let chs = usize::from(self.spec.channels());
        let frames = (buf.len() / chs).min(self.end.saturating_sub(self.cursor));
        let Some(count) = NonZeroUsize::new(frames * chs) else {
            let position = self.position();
            return Ok(ReadOutcome::Eof { position });
        };
        let start = u64::try_from(self.cursor).unwrap();
        for frame in buf.chunks_exact_mut(chs).take(frames) {
            let val = f32::from(u16::try_from(self.cursor).unwrap()) + self.offset;
            for (ch, s) in frame.iter_mut().enumerate() {
                *s = [val, -val][ch % 2];
            }
            self.cursor += 1;
        }
        let (n, sr) = (u64::try_from(frames).unwrap(), self.spec.sample_rate);
        let source_span = match self.mapping {
            Some(m) => m.for_output_range(start..start + n),
            None => SourceSpan::new(start, start + n, sr, n),
        };
        if std::mem::take(&mut self.fail_after_prefix) {
            let failure = crate::TrackFailureKind::ChannelClosed;
            self.bus.publish(AudioEvent::TrackFailed { failure });
        }
        let position = self.position();
        Ok(ReadOutcome::Frames {
            count,
            position,
            source_span,
        })
    }
    fn read_planar<'a>(&mut self, _: &'a mut [&'a mut [f32]]) -> ReadRes {
        panic!("cached planar read reached the decoder")
    }
    fn spec(&self) -> AudioSpec {
        self.spec
    }
}
impl AudioControl for Decoder {
    fn seek(&mut self, target: Duration) -> ReadRes<SeekOutcome> {
        self.seeks += 1;
        if self.fail_seeks {
            return Err(SEEK_ERR.into());
        }
        let n = usize::try_from(self.spec.frame_at(target).unwrap()).unwrap();
        let n = n.saturating_sub(self.coarse_back) + self.overshoot;
        let cursor = match self.mapping {
            None => n,
            Some(m) => {
                let num = u128::try_from(n).unwrap() * u128::from(m.sample_rate().get());
                let den = NonZeroU128::from(self.spec.sample_rate);
                let out = m.source_inverse(0).unwrap().output_at((num, den));
                out.map_or(0, |(n, d)| usize::try_from(n / d.get()).unwrap())
            }
        };
        self.landing = self.pending.then_some(cursor);
        if self.pending {
            let reason = StreamPending::NotReady(NotReadyCause::OperationPending);
            return Ok(SeekOutcome::Pending { target, reason });
        }
        self.cursor = cursor;
        let landed_at = self.position();
        Ok(SeekOutcome::Landed { target, landed_at })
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
type Disc = Option<SourceDiscontinuity>;
impl Chunked {
    pub(super) fn from_decoder(d: Decoder, rep: Disc, v: Option<usize>) -> Self {
        Self {
            decoder: d,
            reported: rep,
            variant: v,
            ..Self::default()
        }
    }
}
pub(super) fn identified(abr: Option<&CancelScope>, offset: f32) -> Chunked {
    let h = abr.map(|s| abr_handle(7, s.token()));
    let d = Decoder::with(16 * PAGE + 3, 0, offset, h);
    let rep = Some(SourceDiscontinuity::new(0, d.spec));
    Chunked::from_decoder(d, rep, Some(7))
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
            fn seek(&mut self, target: Duration) -> ReadRes<SeekOutcome>;
            fn set_host_sample_rate(&mut self, rate: NonZeroU32);
        }
    }
}
impl AudioRead for Chunked {
    fn current_packet(&self) -> Option<AudioChunkInfo> {
        let want = (self.spec(), self.decoder.revision, self.variant);
        self.last_packet
            .filter(|m| (m.spec, m.source_revision, m.variant_index) == want)
    }
    fn next_chunk(&mut self) -> ReadRes<ChunkOutcome> {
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
    fn read_with_source<'a>(&mut self, out: ReadBuffer<'a, 'a>) -> ReadRes<SourceRead> {
        let (ts, off) = (self.position(), u64::try_from(self.decoder.cursor).unwrap());
        let (res, _) = self.decoder.read_with_source(out)?;
        let mut m = AudioChunkInfo::default();
        if let ReadOutcome::Frames {
            count,
            position,
            source_span,
        } = res
        {
            (m.spec, m.source_span) = (self.spec(), source_span);
            m.frames = u32::try_from(count.get() / 2).unwrap();
            (m.timestamp, m.end_timestamp) = (ts, position);
            (m.frame_offset, m.lane_frame) = (off, [off, 0][usize::from(self.restart_lane)]);
            (m.source_revision, m.variant_index) = (self.decoder.revision, self.variant);
            self.last_packet = Some(m);
            return Ok((res, Some((m, 0))));
        }
        Ok((res, None))
    }
    fn supports_chunks(&self) -> bool {
        true
    }
    delegate::delegate! {
        to self.decoder {
            fn position(&self) -> Duration;
            fn read(&mut self, data: &mut [f32]) -> ReadRes;
            fn read_planar<'a>(&mut self, output: &'a mut [&'a mut [f32]]) -> ReadRes;
            fn spec(&self) -> AudioSpec;
        }
    }
}
struct Deferred(Chunked, Arc<PlayheadState>, bool);
impl AudioSource for Deferred {
    type Chunk = AudioChunk;
    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.2.then(|| SourceDiscontinuity::new(0, self.0.spec()))
    }
    fn host_sample_rate(&self) -> Option<NonZeroU32> {
        Some(self.0.spec().sample_rate)
    }
    fn seek(&mut self, target: Duration) -> ReadRes<SeekOutcome> {
        let outcome = self.0.seek(target)?;
        self.1.set_position(self.0.position());
        Ok(outcome)
    }
    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        self.0.set_host_sample_rate(rate);
    }
    fn step_track(&mut self) -> TrackStep<AudioChunk> {
        let Ok(ChunkOutcome::Chunk(c)) = self.0.next_chunk() else {
            panic!()
        };
        TrackStep::Produced(Fetch::data(*c))
    }
}
pub(super) fn deferred(s: &CancelScope, r: bool, b: usize, o: usize) -> (Audio<()>, AbrHandle) {
    let (ph, abr) = (Arc::new(PlayheadState::new()), abr_handle(1, s.token()));
    let mut d = Decoder::with(16 * PAGE + 3, 0, 0., None);
    let sp = d.spec;
    (d.coarse_back, d.overshoot) = (b, o);
    let src = Deferred(Chunked::from_decoder(d, None, None), ph.clone(), r);
    let audio = Audio::with_source(src, sp, ph, Some(abr.clone()), &s.token());
    (audio, abr)
}
pub(super) fn cache(s: &CancelScope) -> AudioCache<test_pools::TestPools> {
    let cfg = AudioCacheConfig::new(6 * BYTES, PAGE);
    let pools = test_pools::pools_with_budget(6 * BYTES);
    AudioCache::try_new::<f32>(cfg, pools, &s.token()).unwrap()
}
pub(super) fn wrap<R: AudioReader>(c: AudioCache<test_pools::TestPools>, s: R) -> Cached<R> {
    c.wrap_reader(s, TrackScope::new(1)).unwrap()
}
pub(super) fn setup() -> (CancelScope, Cached) {
    let scope = CancelScope::new(None);
    let r = wrap(cache(&scope), Decoder::default());
    (scope, r)
}
pub(super) fn setup_chunked() -> (CancelScope, Cached<Chunked>) {
    let scope = CancelScope::new(None);
    let r = wrap(cache(&scope), Chunked::default());
    (scope, r)
}
pub(super) fn setup_deferred(report: bool, back: usize, over: usize) -> DefSetup {
    let scope = CancelScope::new(None);
    let (src, abr) = deferred(&scope, report, back, over);
    let r = wrap(cache(&scope), src);
    (scope, r, abr)
}
pub(super) fn drain<R: AudioRead>(reader: &mut R, pages: usize) {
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
