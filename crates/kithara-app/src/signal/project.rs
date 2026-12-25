use std::{collections::BTreeMap, num::NonZeroU32, path::Path};

use kithara::{
    abr::{AbrMode, VariantInfo},
    audio::{AudioEvent as AuE, DecoderEvent as DeE},
    effects::GainDb,
    events::TrackId,
    host::{OutputDeviceSnapshot as ODS, SessionSampleRate as SSR},
    platform::sync::Mutex,
    play::{
        DeviceStage, EngineEvent as EE, ItemRole, OutputMode, PathEvidence, PathInputs, Pitch,
        PlayerEvent as PE, PlayerStatus, ResamplerStage, SessionEvent, SignalPathSnapshot,
        SourceProtocol as SP, StretchBackendKind as SBK, StretchKind as SK, TrackSettings,
        TransportOrigin as TO,
    },
    queue::{QueueEvent as QE, TrackEntry, TrackStatus},
    signal::ChannelLayout,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::Playable;

use crate::{analysis::AnalysisEvent as AE, deck::EqMode, pools::AppQueueControl, state::UiState};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalOutputContext {
    pub(crate) active_track: Option<TrackId>,
    pub(crate) device: Option<DeviceStage>,
    pub(crate) eq_mode: EqMode,
    pub(crate) stretch_backend: Option<SBK>,
    pub(crate) eq_killed: bool,
}

impl SignalOutputContext {
    pub(crate) fn new(dev: &ODS, rate: SSR, block: Option<NonZeroU32>, backend: SK) -> Self {
        const KINDS: [SBK; 3] = [SBK::Unknown, SBK::Signalsmith, SBK::Bungee];
        let a = dev.active.as_ref();
        let kind = KINDS
            .get(usize::from(u8::from(backend)))
            .copied()
            .unwrap_or(SBK::Unknown);
        let mut d = shared_device();
        (d.name, d.block_frames) = (a.map(|i| i.name.clone()), block.map(NonZeroU32::get));
        d.sample_rate_hz = rate.measured.filter(|&h| h > 0);
        d.channels = a.map(|i| i.channels).filter(|&c| c > 0);
        let mut out = Self::default();
        (out.device, out.stretch_backend) = (Some(d), Some(kind));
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
    (queue.status() == PlayerStatus::ReadyToPlay).then(|| queue.current()?.id)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum XS {
    #[default]
    Idle,
    Starting,
    Active(Option<TrackId>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrackSignalFacts {
    pub(crate) media: MediaInfo,
    decoder_resampler: Option<ResamplerStage>,
    playback_resampler: Option<ResamplerStage>,
    source_bit_depth: Option<u16>,
    source_bitrate_kbps: Option<u32>,
    source_layout: Option<ChannelLayout>,
    has_generation: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalObservation {
    pub(crate) tracks: BTreeMap<TrackId, TrackSignalFacts>,
    crossfade: XS,
}

impl SignalObservation {
    pub(crate) fn crossfade_active(&self, track: TrackId) -> bool {
        matches!(self.crossfade, XS::Starting | XS::Active(None))
            || self.crossfade == XS::Active(Some(track))
    }

    pub(crate) fn retain_tracks(&mut self, tracks: &[TrackEntry]) {
        let has = |id: TrackId| tracks.iter().any(|t| t.id == id);
        self.tracks.retain(|id, _| has(*id));
        if matches!(self.crossfade, XS::Active(Some(id)) if !has(id)) {
            self.crossfade = XS::Idle;
        }
    }

    fn clear_route_facts(&mut self) {
        self.crossfade = XS::Idle;
        for f in self.tracks.values_mut() {
            (f.decoder_resampler, f.playback_resampler) = (None, None);
        }
    }

    pub(crate) fn observe_in(s: &Mutex<UiState>, e: &AE, t: Option<TrackId>, c: Option<TrackId>) {
        match e {
            AE::Decoder(d) => s.lock().signal.observe_decoder(d, t),
            AE::Audio(AuE::PlaybackProgress { .. }) => {}
            AE::Audio(a) => s.lock().signal.observe_audio(a, t),
            AE::Session(SessionEvent::RouteChanged { .. }) => s.lock().signal.clear_route_facts(),
            _ => s.lock().signal.observe_crossfade(e, c),
        }
    }

    fn observe_crossfade(&mut self, event: &AE, current: Option<TrackId>) {
        let begun = current.map_or(XS::Starting, |id| XS::Active(Some(id)));
        let hit = |id: TrackId| self.crossfade == XS::Active(Some(id));
        self.crossfade = match event {
            AE::Queue(QE::CrossfadeStarted { settings }) if !settings.duration.is_zero() => begun,
            AE::Engine(EE::CrossfadeStarted { duration, .. }) if !duration.is_zero() => begun,
            AE::Queue(QE::CurrentTrackChanged { id: Some(id) }) => match self.crossfade {
                XS::Starting => XS::Active(Some(*id)),
                XS::Active(Some(cur)) if cur == *id => self.crossfade,
                _ => XS::Idle,
            },
            AE::Player(PE::ItemDidPlayToEnd { item } | PE::ItemDidFail { item, .. })
                if matches!(item, ItemRole::Outgoing(_)) =>
            {
                XS::Idle
            }
            AE::Queue(QE::TrackRemoved { id }) if hit(*id) => XS::Idle,
            AE::Queue(QE::CurrentTrackChanged { id: None } | QE::QueueEnded)
            | AE::Engine(EE::CrossfadeCompleted { .. } | EE::CrossfadeCancelled | EE::Stopped) => {
                XS::Idle
            }
            _ => return,
        };
    }

    fn observe_decoder(&mut self, event: &DeE, track: Option<TrackId>) {
        const FLOOR: u32 = 10_000;
        const SCALE: u32 = 1_000;
        let Some(id) = track else { return };
        if let DeE::DecoderChanged {
            codec,
            container,
            sample_rate,
            channels,
            bit_depth,
            bitrate,
            variant,
            ..
        } = event
        {
            let (e, mut m) = (self.tracks.entry(id).or_default(), MediaInfo::default());
            (m.codec, m.container, m.variant_index) = (*codec, *container, *variant);
            m.channels = (*channels > 0).then_some(*channels);
            m.sample_rate = (*sample_rate > 0).then_some(*sample_rate);
            (e.media, e.has_generation, e.source_bit_depth) = (m, true, *bit_depth);
            (e.decoder_resampler, e.playback_resampler) = (None, None);
            e.source_layout = e.source_layout.filter(|l| l.channels() == *channels);
            e.source_bitrate_kbps = bitrate
                .filter(|&x| x > 0)
                .map(|r| if r >= FLOOR { r / SCALE } else { r });
        } else if let DeE::ResamplerConfigured {
            input_rate,
            output_rate,
            bypassed,
            ..
        } = event
        {
            let e = self.tracks.entry(id).or_default();
            e.media.sample_rate = (*input_rate > 0)
                .then_some(*input_rate)
                .or(e.media.sample_rate);
            e.decoder_resampler = Some(resampler(*input_rate, *output_rate, *bypassed));
        }
    }

    fn observe_audio(&mut self, event: &AuE, track: Option<TrackId>) {
        let Some(id) = track else { return };
        if let AuE::FormatDetected { spec } | AuE::FormatChanged { new: spec, .. } = event {
            let e = self.tracks.entry(id).or_default();
            (e.has_generation, e.source_layout) = (true, Some(spec.layout));
            e.media.sample_rate.get_or_insert(spec.sample_rate.get());
            let ch = (spec.channels() > 0).then_some(spec.channels());
            e.media.channels = e.media.channels.or(ch);
        } else if let AuE::PlaybackResamplerConfigured {
            host_sample_rate: hr,
            source_sample_rate: sr,
            active,
            ..
        } = event
        {
            let e = self.tracks.entry(id).or_default();
            if *sr > 0 && e.decoder_resampler.is_none() {
                e.media.sample_rate = Some(*sr);
            }
            e.playback_resampler = Some(resampler(*sr, *hr, !*active));
        }
    }
}

fn resampler(src: u32, dst: u32, off: bool) -> ResamplerStage {
    ResamplerStage {
        input_rate_hz: (src > 0).then_some(src),
        output_rate_hz: (dst > 0).then_some(dst),
        bypassed: Some(off),
    }
}

pub(crate) struct DeckSignalQuery<'deck> {
    pub(crate) catalogue: Option<&'deck Playable>,
    pub(crate) eq_bands: &'deck [GainDb],
    pub(crate) output: &'deck SignalOutputContext,
    pub(crate) state: &'deck UiState,
    pub(crate) settings: TrackSettings,
    pub(crate) warp_controls_available: bool,
}

pub(crate) fn project_deck_signal_path(q: &DeckSignalQuery<'_>) -> Option<SignalPathSnapshot> {
    const BPS_PER_KBPS: u64 = 1_000;
    let (st, out) = (q.state, q.output);
    let active_id = out.active_track?;
    let bad = |s: &TrackStatus| matches!(s, TrackStatus::Failed(_) | TrackStatus::Cancelled);
    let keep = |t: &&TrackEntry| t.id == active_id && !bad(&t.status);
    let track = st.tracks.iter().find(keep)?;
    let empty = TrackSignalFacts::default();
    let facts = st.signal.tracks.get(&track.id).unwrap_or(&empty);
    let hls = is_hls(st, q.catalogue, track);
    let pitch = q.settings.controls().pitch();
    let (Pitch::Vinyl { shift } | Pitch::Held { shift }) = pitch;
    let keylock = q.warp_controls_available && pitch.keylock();
    let shifted = q.warp_controls_available && i8::from(shift) != 0;
    let non_zero = |g: &GainDb| !f32::from(*g).abs().total_cmp(&0.0).is_eq();
    let n_eq = out.eq_mode.bands().len();
    let eq_on = q.eq_bands.iter().take(n_eq).any(non_zero);
    let bitrate = facts.source_bitrate_kbps.or_else(|| {
        u32::try_from(matching_abr(st, facts, hls)?.bandwidth_bps? / BPS_PER_KBPS).ok()
    });
    let speed_on = st.speed.is_finite() && !st.speed.total_cmp(&1.0).is_eq();
    let url = track.url.as_deref().unwrap_or("");
    let adaptive = !matches!(st.abr_mode, Some(AbrMode::Manual(_)));
    let transport = if hls {
        TO::Hls { adaptive }
    } else if url.starts_with("http://") || url.starts_with("https://") {
        TO::RemoteProgressive
    } else {
        TO::Local
    };
    Some(SignalPathSnapshot::from(&PathInputs {
        transport,
        media: merged_media(st, track, facts, hls),
        source_bit_depth: facts.source_bit_depth,
        source_bitrate_kbps: bitrate,
        source_format: None,
        source_layout: facts.source_layout,
        loudness_trim_db: None,
        speed: st.speed,
        keylock,
        stretch_active: keylock || shifted || speed_on,
        stretch_backend: out.stretch_backend,
        eq_active: out.eq_killed || eq_on,
        fx_active: false,
        limiter_active: false,
        crossfade_active: st.signal.crossfade_active(track.id),
        decoder_resampler: facts.decoder_resampler,
        playback_resampler: facts.playback_resampler,
        os_resampler_active: None,
        device: out.device.clone().unwrap_or_else(shared_device),
        evidence: PathEvidence::default(),
    }))
}

fn url_path(track: &TrackEntry) -> &str {
    let url = track.url.as_deref().unwrap_or("");
    url.split(['?', '#']).next().unwrap_or(url)
}

fn is_hls(state: &UiState, cat: Option<&Playable>, track: &TrackEntry) -> bool {
    let (m3u8, src) = (url_path(track).ends_with(".m3u8"), track.url.as_deref());
    let choice = cat.and_then(|c| c.choices.iter().find(|ch| src == Some(ch.source.as_str())));
    let abr = !track.source_changing
        && (state.active_variant.is_some() || !state.abr_variants.is_empty());
    match (track.protocol, choice) {
        (Some(SP::Hls), _) => true,
        (Some(SP::File), _) => false,
        (None, Some(ch)) => ch.adaptive || m3u8,
        (None, None) => m3u8 || abr,
    }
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
    let ext = (!hls || !facts.has_generation)
        .then(|| Path::new(url_path(tr)).extension()?.to_str())
        .flatten();
    let ec = ext.and_then(AudioCodec::parse_extension);
    let ef = ext.and_then(ContainerFormat::parse_extension);
    (m.codec, m.container) = (m.codec.or(vc).or(ec), m.container.or(vf).or(ef));
    m
}
