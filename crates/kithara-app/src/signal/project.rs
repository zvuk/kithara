use std::{collections::BTreeMap, path::Path};

use kithara::{
    abr::{AbrMode, VariantInfo},
    audio::{AudioEvent as AuE, DecoderEvent as DeE},
    events::TrackId,
    host::{OutputDeviceSnapshot as ODS, SessionSampleRate as SSR},
    platform::sync::Mutex,
    play::{
        DeviceStage, EngineEvent as EE, ItemRole::Outgoing, OutputMode, PathEvidence, PathInputs,
        Pitch, PlayerEvent as PE, PlayerStatus, ResamplerStage, SessionEvent, SignalPathSnapshot,
        SourceProtocol as SP, StretchBackendKind as SBK, StretchKind as SK, TrackSettings,
        TransportOrigin as TO,
    },
    queue::{QueueEvent as QE, TrackEntry, TrackStatus},
    signal::ChannelLayout,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::Playable;

use crate::{
    analysis::{AnalysisEvent as AE, DeckSignalEvent as DSE},
    pools::AppQueueControl,
    state::UiState,
};

pub(crate) type EventScope = (Option<TrackId>, u64, bool);
pub(crate) type SignalSnapIn<'ui> = (
    &'ui UiState,
    Option<&'ui Playable>,
    &'ui SignalOutputContext,
);

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalOutputContext {
    pub(crate) active_track: Option<TrackId>,
    pub(crate) device: Option<DeviceStage>,
    pub(crate) stretch_backend: Option<SBK>,
    pub(crate) eq_active: bool,
}

impl SignalOutputContext {
    pub(crate) fn new(dev: &ODS, rate: SSR, backend: SK) -> Self {
        const KINDS: [SBK; 3] = [SBK::Unknown, SBK::Signalsmith, SBK::Bungee];
        let (a, mut d) = (dev.active.as_ref(), shared_device());
        (d.name, d.sample_rate_hz) = (a.map(|i| i.name.clone()), rate.measured.filter(|&h| h > 0));
        d.channels = a.map(|i| i.channels).filter(|&c| c > 0);
        let k = KINDS.get(usize::from(u8::from(backend))).copied();
        let mut out = Self::default();
        (out.device, out.stretch_backend) = (Some(d), Some(k.unwrap_or(SBK::Unknown)));
        out
    }
}

pub(crate) const fn shared_device() -> DeviceStage {
    DeviceStage {
        name: None,
        sample_rate_hz: None,
        block_frames: None,
        channels: None,
        layout: None,
        sample_format: None,
        mode: OutputMode::SharedMixer,
    }
}

pub(crate) fn loaded_track_id(queue: &AppQueueControl) -> Option<TrackId> {
    (queue.status() == PlayerStatus::ReadyToPlay).then_some(())?;
    queue.current().map(|t| t.id)
}

pub(crate) fn applied_eq_active(q: &AppQueueControl) -> bool {
    let nz = |g: f32| g.is_finite() && !g.abs().total_cmp(&0.0).is_eq();
    (0..q.eq_band_count()).any(|b| q.eq_killed(b) == Some(true) || q.eq_gain(b).is_some_and(nz))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrackSignalFacts {
    pub(crate) media: MediaInfo,
    resamplers: (Option<ResamplerStage>, Option<ResamplerStage>),
    source_bit_depth: Option<u16>,
    source_bitrate_kbps: Option<u32>,
    source_layout: Option<ChannelLayout>,
    scope: (u64, u64, u64),
    has_generation: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalObservation {
    pub(crate) tracks: BTreeMap<TrackId, TrackSignalFacts>,
    staged: BTreeMap<TrackId, TrackSignalFacts>,
    crossfade: Option<Option<TrackId>>,
}

impl SignalObservation {
    pub(crate) fn crossfade_active(&self, track: TrackId) -> bool {
        self.crossfade
            .is_some_and(|x| x.is_none() || x == Some(track))
    }

    pub(crate) fn retain_tracks(&mut self, tracks: &[TrackEntry]) {
        let has = |id: TrackId| tracks.iter().any(|t| t.id == id);
        self.tracks.retain(|id, _| has(*id));
        self.staged.retain(|id, _| has(*id));
        if self.crossfade.flatten().is_some_and(|id| !has(id)) {
            self.crossfade = None;
        }
    }

    fn clear_route_facts(&mut self) {
        self.crossfade = None;
        for f in self.tracks.values_mut().chain(self.staged.values_mut()) {
            f.resamplers = (None, None);
        }
    }

    fn commit_staged(&mut self, id: TrackId) {
        let floor = self.tracks.get(&id).map_or(0, |f| f.scope.0.max(f.scope.1));
        let mut next = self.staged.remove(&id).unwrap_or_default();
        next.scope.2 = if floor > 0 { floor + 1 } else { 0 };
        self.tracks.insert(id, next);
    }

    fn restore_staged(&mut self, id: TrackId) {
        if let (Some(s), Some(c)) = (self.staged.remove(&id), self.tracks.get_mut(&id)) {
            c.scope.1 = c.scope.1.max(s.scope.0);
        }
    }

    fn target(&mut self, id: TrackId, s: (u64, bool, bool)) -> Option<&mut TrackSignalFacts> {
        let (o, chg, cur) = s;
        if let Some(&(co, rej, min)) = self.tracks.get(&id).map(|f| &f.scope) {
            if o > 0 && (o < min || o != co && o <= rej) {
                return None;
            }
            if (o == 0 || co == 0) && chg || o > 0 && co > 0 && co != o {
                if chg || cur {
                    let st = self.staged.entry(id).or_default();
                    if o > 0 && st.scope.0 != o {
                        *st = TrackSignalFacts::default();
                        st.scope.0 = o;
                    }
                    return Some(st);
                }
                (o > co).then_some(())?;
                self.tracks.remove(&id);
            }
        }
        let e = self.tracks.entry(id).or_default();
        if e.scope.0 == 0 {
            e.scope.0 = o;
        }
        Some(e)
    }

    pub(crate) fn observe_in(s: &Mutex<UiState>, e: &AE, sc: EventScope, cur: Option<TrackId>) {
        let is_cur = sc.0.is_some() && sc.0 == cur;
        match e {
            AE::Decoder(d) => drop(s.lock().signal.observe_decoder(d, sc, is_cur)),
            AE::Audio(AuE::PlaybackProgress { .. }) => {}
            AE::Audio(a) => drop(s.lock().signal.observe_audio(a, sc, is_cur)),
            AE::Session(SessionEvent::RouteChanged { .. }) => s.lock().signal.clear_route_facts(),
            AE::Signal(DSE::SourceCommitted(id)) => s.lock().signal.commit_staged(*id),
            AE::Signal(DSE::SourceRestored(id)) | AE::Queue(QE::TrackLoadFailed { id, .. }) => {
                s.lock().signal.restore_staged(*id);
            }
            _ => s.lock().signal.observe_lifecycle(e, sc.2, cur),
        }
    }

    fn observe_lifecycle(&mut self, event: &AE, changing: bool, current: Option<TrackId>) {
        if let AE::Queue(QE::CurrentTrackChanged { id: Some(id) }) = event
            && !changing
            && self.staged.contains_key(id)
        {
            self.commit_staged(*id);
        }
        let begun = Some(current);
        self.crossfade = match event {
            AE::Queue(QE::CrossfadeStarted { settings }) if !settings.duration.is_zero() => begun,
            AE::Engine(EE::CrossfadeStarted { duration, .. }) if !duration.is_zero() => begun,
            AE::Queue(QE::CurrentTrackChanged { id: Some(id) }) => match self.crossfade {
                Some(None) => Some(Some(*id)),
                Some(Some(cur)) if cur == *id => self.crossfade,
                _ => None,
            },
            AE::Player(PE::ItemDidPlayToEnd { item: Outgoing(_) }) => None,
            AE::Player(PE::ItemDidFail {
                item: Outgoing(_), ..
            }) => None,
            AE::Queue(QE::TrackRemoved { id }) if self.crossfade == Some(Some(*id)) => None,
            AE::Queue(QE::CurrentTrackChanged { id: None } | QE::QueueEnded) => None,
            AE::Engine(EE::CrossfadeCompleted { .. }) => None,
            AE::Engine(EE::CrossfadeCancelled | EE::Stopped) => None,
            _ => return,
        };
    }

    fn observe_decoder(&mut self, ev: &DeE, (tr, orig, chg): EventScope, cur: bool) -> Option<()> {
        const FLOOR: u32 = 10_000;
        const SCALE: u32 = 1_000;
        let e = self.target(tr?, (orig, chg, cur))?;
        match *ev {
            DeE::DecoderChanged {
                codec,
                container,
                sample_rate: sr,
                channels: ch,
                bit_depth,
                bitrate,
                variant,
                ..
            } => {
                let mut m = MediaInfo::default();
                (m.codec, m.container, m.variant_index) = (codec, container, variant);
                (m.channels, m.sample_rate) = ((ch > 0).then_some(ch), (sr > 0).then_some(sr));
                (e.media, e.has_generation, e.source_bit_depth) = (m, true, bit_depth);
                let sl = e.source_layout.filter(|l| l.channels() == ch);
                (e.resamplers, e.source_layout) = ((None, None), sl);
                let kbps = |r| if r >= FLOOR { r / SCALE } else { r };
                e.source_bitrate_kbps = bitrate.filter(|&x| x > 0).map(kbps);
            }
            DeE::ResamplerConfigured {
                input_rate: ir,
                output_rate: or,
                bypassed,
                ..
            } => {
                e.media.sample_rate = (ir > 0).then_some(ir).or(e.media.sample_rate);
                e.resamplers.0 = Some(resampler((ir, or), bypassed));
            }
            _ => {}
        }
        Some(())
    }

    fn observe_audio(&mut self, ev: &AuE, (tr, orig, chg): EventScope, cur: bool) -> Option<()> {
        let e = self.target(tr?, (orig, chg, cur))?;
        match ev {
            AuE::FormatDetected { spec } | AuE::FormatChanged { new: spec, .. } => {
                (e.has_generation, e.source_layout) = (true, Some(spec.layout));
                e.media.sample_rate.get_or_insert(spec.sample_rate.get());
                let ch = (spec.channels() > 0).then_some(spec.channels());
                e.media.channels = e.media.channels.or(ch);
            }
            AuE::PlaybackResamplerConfigured {
                host_sample_rate: hr,
                source_sample_rate: sr,
                active,
                ..
            } => {
                if *sr > 0 && e.resamplers.0.is_none() {
                    e.media.sample_rate = Some(*sr);
                }
                e.resamplers.1 = Some(resampler((*sr, *hr), !*active));
            }
            _ => {}
        }
        Some(())
    }
}

pub(crate) fn resampler((src, dst): (u32, u32), off: bool) -> ResamplerStage {
    let mut s = ResamplerStage::default();
    (s.input_rate_hz, s.output_rate_hz) = ((src > 0).then_some(src), (dst > 0).then_some(dst));
    s.bypassed = Some(off);
    s
}

pub(crate) fn project_deck_signal_path(
    (st, cat, out): SignalSnapIn<'_>,
    (cfg, warp): (TrackSettings, bool),
) -> Option<SignalPathSnapshot> {
    const BPS_PER_KBPS: u64 = 1_000;
    let id = out.active_track?;
    let bad = |t: &&TrackEntry| matches!(t.status, TrackStatus::Failed(_) | TrackStatus::Cancelled);
    let track = st.tracks.iter().find(|t| t.id == id && !bad(t))?;
    let facts = st.signal.tracks.get(&track.id).cloned().unwrap_or_default();
    let (hls, pitch) = (is_hls(st, cat, track), cfg.controls().pitch());
    let (Pitch::Vinyl { shift } | Pitch::Held { shift }) = pitch;
    let (keylock, shifted) = (warp && pitch.keylock(), warp && i8::from(shift) != 0);
    let bitrate = facts.source_bitrate_kbps.or_else(|| {
        u32::try_from(matching_abr(st, &facts, hls)?.bandwidth_bps? / BPS_PER_KBPS).ok()
    });
    let speed_on = st.speed.is_finite() && !st.speed.total_cmp(&1.0).is_eq();
    let url = track.url.as_deref().unwrap_or("");
    let adaptive = !matches!(st.abr_mode, Some(AbrMode::Manual(_)));
    let transport = match (
        hls,
        url.starts_with("http://") || url.starts_with("https://"),
    ) {
        (true, _) => TO::Hls { adaptive },
        (_, true) => TO::RemoteProgressive,
        _ => TO::Local,
    };
    Some(SignalPathSnapshot::from(&PathInputs {
        transport,
        media: merged_media(st, track, &facts, hls),
        source_bit_depth: facts.source_bit_depth,
        source_bitrate_kbps: bitrate,
        source_format: None,
        source_layout: facts.source_layout,
        loudness_trim_db: None,
        speed: st.speed,
        keylock,
        stretch_active: keylock || shifted || speed_on,
        stretch_backend: out.stretch_backend,
        eq_active: out.eq_active,
        fx_active: false,
        limiter_active: false,
        crossfade_active: st.signal.crossfade_active(track.id),
        decoder_resampler: facts.resamplers.0,
        playback_resampler: facts.resamplers.1,
        os_resampler_active: None,
        device: out.device.clone().unwrap_or_else(shared_device),
        evidence: PathEvidence::default(),
    }))
}

fn url_path(track: &TrackEntry) -> &str {
    let url = track.url.as_deref().unwrap_or("");
    url.split(['?', '#']).next().unwrap_or(url)
}

fn url_ext(track: &TrackEntry) -> Option<&str> {
    Path::new(url_path(track)).extension()?.to_str()
}

fn is_hls(st: &UiState, cat: Option<&Playable>, tr: &TrackEntry) -> bool {
    let (m3u8, src) = (url_path(tr).ends_with(".m3u8"), tr.url.as_deref());
    if let Some(ch) = cat.and_then(|c| c.choices.iter().find(|x| src == Some(x.source.as_str()))) {
        return ch.adaptive || m3u8;
    }
    let file = url_ext(tr).and_then(ContainerFormat::parse_extension);
    if m3u8 || file.is_some() {
        return m3u8;
    }
    let abr = st.active_variant.is_some() || !st.abr_variants.is_empty();
    let p = (!tr.source_changing).then_some(tr.protocol).flatten();
    p.map_or(abr, |x| x == SP::Hls)
}

fn parse_variant(v: &VariantInfo) -> (Option<u32>, Option<AudioCodec>, Option<ContainerFormat>) {
    let idx = u32::try_from(v.variant_index.get()).ok();
    let vc = v.codecs.as_deref().and_then(AudioCodec::parse_hls_codec);
    let vf = v.container.as_deref().and_then(ContainerFormat::parse_mime);
    (idx, vc, vf)
}

fn matching_abr<'s>(s: &'s UiState, f: &TrackSignalFacts, hls: bool) -> Option<&'s VariantInfo> {
    let active = hls.then_some(s.active_variant.as_ref()).flatten()?;
    if !f.has_generation {
        return Some(active);
    }
    let (idx, codec, _) = parse_variant(active);
    let same_c = codec.is_none_or(|c| f.media.codec.is_none_or(|fc| fc == c));
    (f.media.variant_index.is_some() && f.media.variant_index == idx && same_c).then_some(active)
}

fn merged_media(st: &UiState, tr: &TrackEntry, facts: &TrackSignalFacts, hls: bool) -> MediaInfo {
    let mut m = facts.media.clone();
    let (idx, vc, vf) = matching_abr(st, facts, hls).map_or((None, None, None), parse_variant);
    m.variant_index = hls.then(|| m.variant_index.or(idx)).flatten();
    let ext = [None, url_ext(tr)][usize::from(!hls || !facts.has_generation)];
    let ec = ext.and_then(AudioCodec::parse_extension);
    let ef = ext.and_then(ContainerFormat::parse_extension);
    (m.codec, m.container) = (m.codec.or(vc).or(ec), m.container.or(vf).or(ef));
    m
}
