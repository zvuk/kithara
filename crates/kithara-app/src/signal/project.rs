use std::{collections::BTreeMap, path::Path};

use kithara::{
    abr::{AbrMode, VariantInfo},
    audio::{AudioEvent as AuE, DecoderEvent as DeE},
    events::TrackId,
    host::{OutputDeviceSnapshot as ODS, SessionSampleRate as SSR},
    platform::sync::Mutex,
    play::{
        DeviceStage,
        EngineEvent::{self as EE, CrossfadeCancelled as XC, CrossfadeCompleted as XD, Stopped},
        ItemRole::Outgoing,
        OutputMode, PathEvidence, PathInputs, Pitch, PlayerEvent as PE, PlayerStatus,
        ResamplerStage, SessionEvent, SignalPathSnapshot, SourceProtocol as SP,
        StretchBackendKind as SBK, StretchKind as SK, TrackSettings, TransportOrigin as TO,
    },
    queue::{QueueEvent as QE, TrackEntry, TrackStatus},
    signal::ChannelLayout,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::Playable as Cat;
use kithara_events::EventMeta;

use crate::{
    analysis::{AnalysisEvent as AE, DeckSignalEvent as DSE},
    pools::AppQueueControl,
    state::UiState,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EventScope {
    pub(crate) track: Option<TrackId>,
    pub(crate) changing: bool,
    pub(crate) origin: u64,
    pub(crate) seq: u64,
}

impl From<&EventMeta> for EventScope {
    fn from(meta: &EventMeta) -> Self {
        Self {
            track: meta.track,
            changing: false,
            origin: meta.origin,
            seq: meta.seq,
        }
    }
}

pub(crate) type SignalSnapIn<'ui> = (&'ui UiState, Option<&'ui Cat>, &'ui SignalOutputContext);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalOutputContext {
    pub(crate) active_track: Option<TrackId>,
    pub(crate) device: Option<DeviceStage>,
    pub(crate) pitch: Option<Pitch>,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TrackScope {
    min_origin: u64,
    origin: u64,
    rejected_max: u64,
    rejected_min: u64,
}

impl TrackScope {
    const fn rejects(self, origin: u64) -> bool {
        origin == 0
            || origin < self.min_origin
            || origin < self.origin
            || (origin != self.origin && origin >= self.rejected_min && origin <= self.rejected_max)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActiveCrossfade {
    incoming: Option<TrackId>,
    outgoing: Option<TrackId>,
    started: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrackSignalFacts {
    pub(crate) media: MediaInfo,
    decoder_resampler: Option<(u64, ResamplerStage)>,
    decoder_seq: Option<u64>,
    playback_resampler: Option<(u64, ResamplerStage)>,
    source_bit_depth: Option<u16>,
    source_bitrate_kbps: Option<u32>,
    source_layout: Option<(u64, ChannelLayout)>,
    scope: TrackScope,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalObservation {
    pub(crate) tracks: BTreeMap<TrackId, TrackSignalFacts>,
    staged: BTreeMap<TrackId, TrackSignalFacts>,
    crossfade: Option<ActiveCrossfade>,
    route_seq: Option<u64>,
}

impl TrackSignalFacts {
    fn discard_resamplers_through(&mut self, seq: u64) {
        self.decoder_resampler = self.decoder_resampler.filter(|(stamp, _)| *stamp > seq);
        self.playback_resampler = self.playback_resampler.filter(|(stamp, _)| *stamp > seq);
    }

    const fn has_generation(&self) -> bool {
        self.decoder_seq.is_some() || self.source_layout.is_some()
    }
}

impl SignalObservation {
    fn clear_route_facts(&mut self, seq: u64) {
        self.route_seq = self.route_seq.max(Some(seq));
        self.crossfade = self.crossfade.filter(|xf| xf.started > seq);
        for facts in self.tracks.values_mut().chain(self.staged.values_mut()) {
            facts.discard_resamplers_through(seq);
        }
    }

    fn commit_staged(&mut self, id: TrackId) {
        let floor = self
            .tracks
            .get(&id)
            .map_or(0, |f| f.scope.origin.max(f.scope.rejected_max));
        let mut next = self.staged.remove(&id).unwrap_or_default();
        next.scope.min_origin = floor.saturating_add(1);
        self.tracks.insert(id, next);
    }

    pub(crate) fn crossfade_active(&self, track: TrackId) -> bool {
        self.crossfade
            .is_some_and(|xf| xf.incoming.is_none_or(|inc| inc == track))
    }

    fn observe_media(&mut self, event: &AE, sc: EventScope, current: bool) {
        const FLOOR: u32 = 10_000;
        const SCALE: u32 = 1_000;
        let seq = sc.seq;
        let before_route = self.route_seq.is_some_and(|route| seq <= route);
        if before_route
            && matches!(
                event,
                AE::Decoder(DeE::ResamplerConfigured { .. })
                    | AE::Audio(AuE::PlaybackResamplerConfigured { .. })
            )
        {
            return;
        }
        let Some(facts) = sc.track.and_then(|id| self.target(id, sc, current)) else {
            return;
        };
        if facts.decoder_seq.is_some_and(|decoder| seq < decoder) {
            return;
        }
        match *event {
            AE::Audio(AuE::FormatDetected { spec } | AuE::FormatChanged { new: spec, .. }) => {
                if facts.source_layout.is_some_and(|(stamp, _)| seq < stamp) {
                    return;
                }
                facts.source_layout = Some((seq, spec.layout));
                facts
                    .media
                    .sample_rate
                    .get_or_insert_with(|| spec.sample_rate.get());
                if spec.channels() > 0 {
                    facts.media.channels.get_or_insert(spec.channels());
                }
            }
            AE::Audio(AuE::PlaybackResamplerConfigured {
                host_sample_rate,
                source_sample_rate,
                active,
                ..
            }) => {
                if facts
                    .playback_resampler
                    .is_some_and(|(stamp, _)| seq < stamp)
                {
                    return;
                }
                if source_sample_rate > 0 && facts.decoder_resampler.is_none() {
                    facts.media.sample_rate = Some(source_sample_rate);
                }
                let stage = resampler((source_sample_rate, host_sample_rate), !active);
                facts.playback_resampler = Some((seq, stage));
            }
            AE::Decoder(DeE::DecoderChanged {
                codec,
                container,
                sample_rate,
                channels,
                bit_depth,
                bitrate,
                variant,
                ..
            }) => {
                facts.discard_resamplers_through(seq);
                facts.decoder_seq = Some(seq);
                facts.source_bit_depth = bit_depth;
                facts.source_layout = facts
                    .source_layout
                    .filter(|(stamp, layout)| *stamp > seq && layout.channels() == channels);
                let mut media = MediaInfo::default();
                (media.codec, media.container, media.variant_index) = (codec, container, variant);
                media.channels = (channels > 0).then_some(channels);
                media.sample_rate = facts
                    .decoder_resampler
                    .or(facts.playback_resampler)
                    .and_then(|(_, stage)| stage.input_rate_hz)
                    .or((sample_rate > 0).then_some(sample_rate));
                facts.media = media;
                let kbps = |r| if r >= FLOOR { r / SCALE } else { r };
                facts.source_bitrate_kbps = bitrate.filter(|&x| x > 0).map(kbps);
            }
            AE::Decoder(DeE::ResamplerConfigured {
                input_rate,
                output_rate,
                bypassed,
                ..
            }) => {
                if facts
                    .decoder_resampler
                    .is_some_and(|(stamp, _)| seq < stamp)
                {
                    return;
                }
                if input_rate > 0 {
                    facts.media.sample_rate = Some(input_rate);
                }
                let stage = resampler((input_rate, output_rate), bypassed);
                facts.decoder_resampler = Some((seq, stage));
            }
            _ => {}
        }
    }

    pub(crate) fn observe_in(s: &Mutex<UiState>, e: &AE, sc: EventScope, cur: Option<TrackId>) {
        let is_cur = sc.track.is_some() && sc.track == cur;
        match e {
            AE::Decoder(_) | AE::Audio(_) if Self::wants_scope(e) => {
                s.lock().signal.observe_media(e, sc, is_cur);
            }
            AE::Decoder(_) | AE::Audio(_) => {}
            AE::Session(SessionEvent::RouteChanged { .. }) => {
                s.lock().signal.clear_route_facts(sc.seq);
            }
            AE::Signal(DSE::SourceCommitted(id)) => s.lock().signal.commit_staged(*id),
            AE::Signal(DSE::SourceRestored(id)) | AE::Queue(QE::TrackLoadFailed { id, .. }) => {
                s.lock().signal.restore_staged(*id);
            }
            _ => s.lock().signal.observe_lifecycle(e, sc, cur),
        }
    }

    fn observe_lifecycle(&mut self, event: &AE, sc: EventScope, current: Option<TrackId>) {
        if self.crossfade.is_some_and(|xf| sc.seq < xf.started) {
            return;
        }
        let started = ActiveCrossfade {
            incoming: None,
            outgoing: current,
            started: sc.seq,
        };
        self.crossfade = match event {
            AE::Queue(QE::CrossfadeStarted { settings }) if !settings.duration.is_zero() => {
                Some(started)
            }
            AE::Engine(EE::CrossfadeStarted { duration, .. }) if !duration.is_zero() => {
                Some(started)
            }
            AE::Queue(QE::CurrentTrackChanged { id: Some(id) }) => {
                if !sc.changing && self.staged.contains_key(id) {
                    self.commit_staged(*id);
                }
                self.crossfade.and_then(|xf| match xf.incoming {
                    None => Some(ActiveCrossfade {
                        incoming: Some(*id),
                        outgoing: xf.outgoing.filter(|out| out != id),
                        ..xf
                    }),
                    Some(inc) if inc == *id => Some(xf),
                    Some(_) => None,
                })
            }
            AE::Queue(QE::TrackRemoved { id })
                if self.crossfade.is_some_and(|xf| xf.incoming == Some(*id)) =>
            {
                None
            }
            AE::Player(
                PE::ItemDidPlayToEnd { item: Outgoing(r) }
                | PE::ItemDidFail {
                    item: Outgoing(r), ..
                },
            ) if self
                .crossfade
                .is_some_and(|xf| xf.outgoing.is_none_or(|out| out == r.id)) =>
            {
                None
            }
            AE::Queue(QE::CurrentTrackChanged { id: None } | QE::QueueEnded)
            | AE::Engine(XD { .. } | XC | Stopped) => None,
            _ => return,
        };
    }

    fn restore_staged(&mut self, id: TrackId) {
        if let Some(s) = self.staged.remove(&id).filter(|s| s.scope.origin > 0) {
            let c = self.tracks.entry(id).or_default();
            c.scope.rejected_min = if c.scope.rejected_min == 0 {
                s.scope.origin
            } else {
                c.scope.rejected_min.min(s.scope.origin)
            };
            c.scope.rejected_max = c.scope.rejected_max.max(s.scope.origin);
        }
    }

    pub(crate) fn retain_tracks(&mut self, tracks: &[TrackEntry]) {
        let has = |id: TrackId| tracks.iter().any(|t| t.id == id);
        self.tracks.retain(|id, _| has(*id));
        self.staged.retain(|id, _| has(*id));
        if self
            .crossfade
            .and_then(|xf| xf.incoming)
            .is_some_and(|id| !has(id))
        {
            self.crossfade = None;
        }
    }

    fn target(&mut self, id: TrackId, sc: EventScope, cur: bool) -> Option<&mut TrackSignalFacts> {
        let origin = sc.origin;
        let committed = self
            .tracks
            .get(&id)
            .map_or(TrackScope::default(), |f| f.scope);
        if committed.rejects(origin) {
            return None;
        }
        if origin == committed.origin {
            return self.tracks.get_mut(&id);
        }
        let replacing = committed.origin > 0;
        if sc.changing || (cur && replacing) || self.staged.contains_key(&id) {
            let staged = self.staged.entry(id).or_default();
            if origin < staged.scope.origin {
                return None;
            }
            if origin != staged.scope.origin {
                *staged = TrackSignalFacts::default();
                staged.scope.origin = origin;
            }
            return Some(staged);
        }
        let facts = self.tracks.entry(id).or_default();
        if replacing {
            *facts = TrackSignalFacts::default();
        }
        facts.scope.origin = origin;
        Some(facts)
    }

    pub(crate) const fn wants_scope(e: &AE) -> bool {
        matches!(
            e,
            AE::Decoder(DeE::DecoderChanged { .. } | DeE::ResamplerConfigured { .. })
                | AE::Audio(
                    AuE::FormatDetected { .. }
                        | AuE::FormatChanged { .. }
                        | AuE::PlaybackResamplerConfigured { .. }
                )
                | AE::Engine(EE::CrossfadeStarted { .. })
                | AE::Queue(QE::CrossfadeStarted { .. } | QE::CurrentTrackChanged { .. })
        )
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
    let pitch = out.pitch.unwrap_or_else(|| cfg.controls().pitch());
    let hls = is_hls(st, cat, track);
    let (Pitch::Vinyl { shift } | Pitch::Held { shift }) = pitch;
    let (keylock, shifted) = (warp && pitch.keylock(), warp && i8::from(shift) != 0);
    let bitrate = facts.source_bitrate_kbps.or_else(|| {
        u32::try_from(matching_abr(st, &facts, hls)?.bandwidth_bps? / BPS_PER_KBPS).ok()
    });
    let speed_on = st.speed.is_finite() && !st.speed.total_cmp(&1.0).is_eq();
    let url = track.url.as_deref().unwrap_or("");
    let http = url.starts_with("http://") || url.starts_with("https://");
    let adaptive = !matches!(st.abr_mode, Some(AbrMode::Manual(_)));
    let transport = match (hls, http) {
        (true, _) => TO::Hls { adaptive },
        (false, true) => TO::RemoteProgressive,
        (false, false) => TO::Local,
    };
    Some(SignalPathSnapshot::from(&PathInputs {
        transport,
        keylock,
        media: merged_media(st, track, &facts, hls),
        source_bit_depth: facts.source_bit_depth,
        source_bitrate_kbps: bitrate,
        source_format: None,
        source_layout: facts.source_layout.map(|(_, layout)| layout),
        loudness_trim_db: None,
        speed: st.speed,
        stretch_active: keylock || shifted || speed_on,
        stretch_backend: out.stretch_backend,
        eq_active: out.eq_active,
        fx_active: false,
        limiter_active: false,
        crossfade_active: st.signal.crossfade_active(track.id),
        decoder_resampler: facts.decoder_resampler.map(|(_, stage)| stage),
        playback_resampler: facts.playback_resampler.map(|(_, stage)| stage),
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

fn is_hls(st: &UiState, cat: Option<&Cat>, tr: &TrackEntry) -> bool {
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
    if !f.has_generation() {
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
    let ext = (!hls || !facts.has_generation())
        .then(|| url_ext(tr))
        .flatten();
    let ec = ext.and_then(AudioCodec::parse_extension);
    let ef = ext.and_then(ContainerFormat::parse_extension);
    (m.codec, m.container) = (m.codec.or(vc).or(ec), m.container.or(vf).or(ef));
    m
}
