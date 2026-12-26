use std::{collections::BTreeMap, path::Path};

use kithara::{
    abr::{AbrMode, VariantInfo},
    audio::{AudioEvent as AuE, DecoderEvent as DeE},
    events::TrackId,
    host::{OutputDeviceSnapshot as ODS, SessionSampleRate as SSR},
    play::{
        DeviceStage, OutputMode, PathEvidence, PathInputs, Pitch, PlayerStatus, ResamplerStage,
        SignalPathSnapshot, SourceProtocol as SP, StretchBackendKind as SBK, StretchKind as SK,
        TrackSettings, TransportOrigin as TO,
    },
    queue::{TrackEntry, TrackStatus},
    signal::{AudioSpec, ChannelLayout},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::Playable as Cat;
use kithara_events::EventMeta;

use crate::{analysis::AnalysisEvent as AE, pools::AppQueueControl, state::UiState};

pub(crate) type SignalSnapIn<'ui> = (&'ui UiState, Option<&'ui Cat>, &'ui SignalOutputContext);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalOutputContext {
    pub(crate) active_source: Option<(TrackId, u64)>,
    pub(crate) device: Option<DeviceStage>,
    pub(crate) pitch: Option<Pitch>,
    pub(crate) stretch_backend: Option<SBK>,
    pub(crate) crossfade_active: bool,
    pub(crate) eq_active: bool,
    pub(crate) limiter_active: bool,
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

pub(crate) fn loaded_signal_origin(queue: &AppQueueControl) -> Option<(TrackId, u64)> {
    (queue.status() == PlayerStatus::ReadyToPlay).then_some(())?;
    queue.current_signal_origin()
}

pub(crate) fn applied_eq_active(q: &AppQueueControl) -> bool {
    let nz = |g: f32| g.is_finite() && !g.abs().total_cmp(&0.0).is_eq();
    (0..q.eq_band_count()).any(|b| q.eq_killed(b) == Some(true) || q.eq_gain(b).is_some_and(nz))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TrackSignalFacts {
    media: MediaInfo,
    decoder_resampler: Option<(u64, ResamplerStage)>,
    decoder_seq: Option<u64>,
    native_sample_rate: Option<(u64, u32)>,
    playback_resampler: Option<(u64, ResamplerStage)>,
    source_bit_depth: Option<u16>,
    source_bitrate_kbps: Option<u32>,
    source_layout: Option<(u64, ChannelLayout)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalObservation {
    tracks: BTreeMap<TrackId, BTreeMap<u64, TrackSignalFacts>>,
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

    fn observe_decoder_changed(&mut self, seq: u64, event: &DeE) {
        const FLOOR: u32 = 10_000;
        const SCALE: u32 = 1_000;
        let DeE::DecoderChanged {
            codec,
            container,
            sample_rate,
            channels,
            bit_depth,
            bitrate,
            variant,
            ..
        } = *event
        else {
            return;
        };
        self.discard_resamplers_through(seq);
        self.decoder_seq = Some(seq);
        self.source_bit_depth = bit_depth;
        self.source_layout = self
            .source_layout
            .filter(|(stamp, layout)| *stamp > seq && layout.channels() == channels);
        self.native_sample_rate = self.native_sample_rate.filter(|(stamp, _)| *stamp > seq);
        let mut media = MediaInfo::default();
        (media.codec, media.container, media.variant_index) = (codec, container, variant);
        media.channels = (channels > 0).then_some(channels);
        media.sample_rate = self
            .native_sample_rate
            .map(|(_, rate)| rate)
            .or_else(|| {
                self.playback_resampler
                    .and_then(|(_, stage)| stage.input_rate_hz)
            })
            .or_else(|| (sample_rate > 0).then_some(sample_rate));
        self.media = media;
        let kbps = |r| if r >= FLOOR { r / SCALE } else { r };
        self.source_bitrate_kbps = bitrate.filter(|&x| x > 0).map(kbps);
    }

    fn observe_decoder_resampler(&mut self, seq: u64, before_route: bool, event: &DeE) {
        let DeE::ResamplerConfigured {
            input_rate,
            output_rate,
            bypassed,
            ..
        } = *event
        else {
            return;
        };
        if input_rate > 0
            && self
                .native_sample_rate
                .is_none_or(|(stamp, _)| seq >= stamp)
        {
            self.native_sample_rate = Some((seq, input_rate));
            self.media.sample_rate = Some(input_rate);
        }
        if before_route || self.decoder_resampler.is_some_and(|(stamp, _)| seq < stamp) {
            return;
        }
        let stage = resampler((input_rate, output_rate), bypassed);
        self.decoder_resampler = Some((seq, stage));
    }

    fn observe_format(&mut self, seq: u64, spec: AudioSpec) {
        if self.source_layout.is_some_and(|(stamp, _)| seq < stamp) {
            return;
        }
        self.source_layout = Some((seq, spec.layout));
        self.media
            .sample_rate
            .get_or_insert_with(|| spec.sample_rate.get());
        if spec.channels() > 0 {
            self.media.channels.get_or_insert_with(|| spec.channels());
        }
    }

    fn observe_playback_resampler(&mut self, seq: u64, event: &AuE) {
        let AuE::PlaybackResamplerConfigured {
            host_sample_rate,
            source_sample_rate,
            active,
            ..
        } = *event
        else {
            return;
        };
        if self
            .playback_resampler
            .is_some_and(|(stamp, _)| seq < stamp)
        {
            return;
        }
        if source_sample_rate > 0 && self.native_sample_rate.is_none() {
            self.media.sample_rate = Some(source_sample_rate);
        }
        let stage = resampler((source_sample_rate, host_sample_rate), !active);
        self.playback_resampler = Some((seq, stage));
    }

    fn playback_stage(&self) -> Option<ResamplerStage> {
        let (_, playback) = self.playback_resampler?;
        if let Some((_, decoder)) = self.decoder_resampler
            && decoder == playback
            && decoder.input_rate_hz.is_some()
            && decoder.bypassed == Some(false)
            && let Some(rate) = decoder.output_rate_hz
        {
            return Some(resampler((rate, rate), true));
        }
        Some(playback)
    }
}

impl SignalObservation {
    pub(crate) fn clear_route_facts(&mut self, seq: u64) {
        self.route_seq = self.route_seq.max(Some(seq));
        for facts in self.tracks.values_mut().flat_map(BTreeMap::values_mut) {
            facts.discard_resamplers_through(seq);
        }
    }

    pub(crate) fn observe_media(
        &mut self,
        event: &AE,
        meta: &EventMeta,
        current: Option<(TrackId, u64)>,
    ) {
        let seq = meta.seq;
        let before_route = self.route_seq.is_some_and(|route| seq <= route);
        if before_route && matches!(event, AE::Audio(AuE::PlaybackResamplerConfigured { .. })) {
            return;
        }
        let Some(id) = meta.track else {
            return;
        };
        let loads = self.tracks.entry(id).or_default();
        let latest = loads
            .keys()
            .next_back()
            .copied()
            .unwrap_or_default()
            .max(meta.origin);
        let keep = |origin| current == Some((id, origin)) || origin == latest;
        if !keep(meta.origin) {
            return;
        }
        loads.retain(|&origin, _| keep(origin));
        let facts = loads.entry(meta.origin).or_default();
        if facts.decoder_seq.is_some_and(|decoder| seq < decoder) {
            return;
        }
        match event {
            AE::Audio(AuE::FormatDetected { spec } | AuE::FormatChanged { new: spec, .. }) => {
                facts.observe_format(seq, *spec);
            }
            AE::Audio(audio @ AuE::PlaybackResamplerConfigured { .. }) => {
                facts.observe_playback_resampler(seq, audio);
            }
            AE::Decoder(decoder @ DeE::DecoderChanged { .. }) => {
                facts.observe_decoder_changed(seq, decoder);
            }
            AE::Decoder(decoder @ DeE::ResamplerConfigured { .. }) => {
                facts.observe_decoder_resampler(seq, before_route, decoder);
            }
            _ => {}
        }
    }

    pub(crate) fn remove(&mut self, id: TrackId) {
        self.tracks.remove(&id);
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
    let (id, origin) = out.active_source?;
    let bad = |t: &&TrackEntry| matches!(t.status, TrackStatus::Failed(_) | TrackStatus::Cancelled);
    let track = st.tracks.iter().find(|t| t.id == id && !bad(t))?;
    let empty = TrackSignalFacts::default();
    let facts = st
        .signal
        .tracks
        .get(&id)
        .and_then(|loads| loads.get(&origin))
        .unwrap_or(&empty);
    let pitch = out.pitch.unwrap_or_else(|| cfg.controls().pitch());
    let hls = is_hls(st, cat, track);
    let (Pitch::Vinyl { shift } | Pitch::Held { shift }) = pitch;
    let (keylock, shifted) = (warp && pitch.keylock(), warp && i8::from(shift) != 0);
    let bitrate = facts.source_bitrate_kbps.or_else(|| {
        u32::try_from(matching_abr(st, facts, hls)?.bandwidth_bps? / BPS_PER_KBPS).ok()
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
        media: merged_media(st, track, facts, hls),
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
        limiter_active: out.limiter_active,
        crossfade_active: out.crossfade_active,
        decoder_resampler: facts.decoder_resampler.map(|(_, stage)| stage),
        playback_resampler: facts.playback_stage(),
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
    if let Some(protocol) = tr.protocol {
        return protocol == SP::Hls;
    }
    let (m3u8, src) = (url_path(tr).ends_with(".m3u8"), tr.url.as_deref());
    if let Some(ch) = cat.and_then(|c| c.choices.iter().find(|x| src == Some(x.source.as_str()))) {
        return ch.adaptive || m3u8;
    }
    let file = url_ext(tr).and_then(ContainerFormat::parse_extension);
    if m3u8 || file.is_some() {
        return m3u8;
    }
    st.active_variant.is_some() || !st.abr_variants.is_empty()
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
