use std::{collections::BTreeMap, num::NonZeroU32, path::Path};

use kithara::{
    abr::{AbrMode, VariantInfo},
    audio::{AudioEvent, DecoderEvent},
    effects::GainDb,
    events::TrackId,
    host::{OutputDeviceSnapshot, SessionSampleRate},
    platform::sync::Mutex,
    play::{
        DeviceStage, OutputMode, PathEvidence, PathInputs, Pitch, PlayerStatus, ResamplerStage,
        SessionEvent, SignalPathSnapshot, SourceProtocol, StretchBackendKind, StretchKind,
        TrackSettings, TransportOrigin,
    },
    queue::{TrackEntry, TrackStatus},
    signal::ChannelLayout,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::Playable;

use crate::{analysis::AnalysisEvent, deck::EqMode, pools::AppQueueControl, state::UiState};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalOutputContext {
    pub(crate) active_track: Option<TrackId>,
    pub(crate) eq_mode: EqMode,
    pub(crate) mode: Option<OutputMode>,
    pub(crate) device_name: Option<String>,
    pub(crate) stretch_backend: Option<StretchBackendKind>,
    pub(crate) channels: Option<u16>,
    pub(crate) block_frames: Option<u32>,
    pub(crate) sample_rate_hz: Option<u32>,
    pub(crate) eq_killed: bool,
}

impl SignalOutputContext {
    pub(crate) fn new(
        device: &OutputDeviceSnapshot,
        sample_rate: SessionSampleRate,
        block_frames: Option<NonZeroU32>,
        backend: StretchKind,
    ) -> Self {
        const BUNGEE_ID: u8 = 2;
        let active = device.active.as_ref();
        Self {
            active_track: None,
            eq_mode: EqMode::default(),
            mode: Some(OutputMode::SharedMixer),
            device_name: active.map(|info| info.name.clone()),
            stretch_backend: Some(match u8::from(backend) {
                1 => StretchBackendKind::Signalsmith,
                BUNGEE_ID => StretchBackendKind::Bungee,
                _ => StretchBackendKind::Unknown,
            }),
            channels: active.map(|info| info.channels).filter(|ch| *ch > 0),
            block_frames: block_frames.map(NonZeroU32::get),
            sample_rate_hz: sample_rate.measured.filter(|hz| *hz > 0),
            eq_killed: false,
        }
    }
}

pub(crate) fn loaded_track_id(queue: &AppQueueControl) -> Option<TrackId> {
    (queue.status() == PlayerStatus::ReadyToPlay)
        .then(|| queue.current().map(|track| track.id))
        .flatten()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrackSignalFacts {
    pub(crate) media: MediaInfo,
    pub(crate) decoder_resampler: Option<ResamplerStage>,
    pub(crate) playback_resampler: Option<ResamplerStage>,
    pub(crate) source_bit_depth: Option<u16>,
    pub(crate) source_bitrate_kbps: Option<u32>,
    pub(crate) source_layout: Option<ChannelLayout>,
    pub(crate) has_generation: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalObservation {
    pub(crate) tracks: BTreeMap<TrackId, TrackSignalFacts>,
}

impl SignalObservation {
    pub(crate) fn retain_tracks(&mut self, tracks: &[TrackEntry]) {
        self.tracks
            .retain(|id, _| tracks.iter().any(|track| track.id == *id));
    }

    fn clear_route_facts(&mut self) {
        for facts in self.tracks.values_mut() {
            facts.decoder_resampler = None;
            facts.playback_resampler = None;
        }
    }

    pub(crate) fn observe_in(
        state: &Mutex<UiState>,
        event: &AnalysisEvent,
        track: Option<TrackId>,
    ) {
        match event {
            AnalysisEvent::Decoder(d) => state.lock().signal.observe_decoder(d, track),
            AnalysisEvent::Audio(a) if !matches!(a, AudioEvent::PlaybackProgress { .. }) => {
                state.lock().signal.observe_audio(a, track);
            }
            AnalysisEvent::Session(SessionEvent::RouteChanged { .. }) => {
                state.lock().signal.clear_route_facts();
            }
            _ => {}
        }
    }

    fn observe_decoder(&mut self, event: &DecoderEvent, track: Option<TrackId>) {
        const FLOOR: u32 = 10_000;
        const SCALE: u32 = 1_000;
        let Some(id) = track else {
            return;
        };
        match event {
            DecoderEvent::DecoderChanged {
                codec,
                container,
                sample_rate,
                channels,
                bit_depth,
                bitrate,
                variant,
                ..
            } => {
                let entry = self.tracks.entry(id).or_default();
                let mut m = MediaInfo::default();
                (m.codec, m.container, m.variant_index) = (*codec, *container, *variant);
                m.channels = (*channels > 0).then_some(*channels);
                m.sample_rate = (*sample_rate > 0).then_some(*sample_rate);
                entry.media = m;
                (
                    entry.has_generation,
                    entry.decoder_resampler,
                    entry.playback_resampler,
                ) = (true, None, None);
                if entry
                    .source_layout
                    .is_some_and(|l| l.channels() != *channels)
                {
                    entry.source_layout = None;
                }
                entry.source_bit_depth = *bit_depth;
                entry.source_bitrate_kbps = bitrate
                    .filter(|v| *v > 0)
                    .map(|r| if r >= FLOOR { r / SCALE } else { r });
            }
            DecoderEvent::ResamplerConfigured {
                input_rate,
                output_rate,
                bypassed,
                ..
            } => {
                self.tracks.entry(id).or_default().decoder_resampler =
                    Some(resampler(*input_rate, *output_rate, *bypassed));
            }
            _ => {}
        }
    }

    fn observe_audio(&mut self, event: &AudioEvent, track: Option<TrackId>) {
        let Some(id) = track else {
            return;
        };
        match event {
            AudioEvent::FormatDetected { spec } | AudioEvent::FormatChanged { new: spec, .. } => {
                let entry = self.tracks.entry(id).or_default();
                entry.has_generation = true;
                entry.source_layout = Some(spec.layout);
                if entry.media.sample_rate.is_none() {
                    entry.media.sample_rate = Some(spec.sample_rate.get());
                }
                if entry.media.channels.is_none() && spec.channels() > 0 {
                    entry.media.channels = Some(spec.channels());
                }
            }
            AudioEvent::PlaybackResamplerConfigured {
                host_sample_rate,
                source_sample_rate,
                active,
                ..
            } => {
                self.tracks.entry(id).or_default().playback_resampler =
                    Some(resampler(*source_sample_rate, *host_sample_rate, !*active));
            }
            _ => {}
        }
    }
}

fn resampler(input: u32, output: u32, bypassed: bool) -> ResamplerStage {
    ResamplerStage {
        input_rate_hz: (input > 0).then_some(input),
        output_rate_hz: (output > 0).then_some(output),
        bypassed: Some(bypassed),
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

pub(crate) fn project_deck_signal_path(query: &DeckSignalQuery<'_>) -> Option<SignalPathSnapshot> {
    const BPS_PER_KBPS: u64 = 1_000;
    let state = query.state;
    let out = query.output;
    let active_id = out.active_track?;
    let track = state
        .tracks
        .iter()
        .find(|item| item.id == active_id)
        .filter(|t| !matches!(t.status, TrackStatus::Failed(_) | TrackStatus::Cancelled))?;
    let default_facts = TrackSignalFacts::default();
    let facts = state.signal.tracks.get(&track.id).unwrap_or(&default_facts);
    let hls = is_hls(state, query.catalogue, track);
    let pitch = query.settings.controls().pitch();
    let (Pitch::Vinyl { shift } | Pitch::Held { shift }) = pitch;
    let keylock = query.warp_controls_available && pitch.keylock();
    let shifted = query.warp_controls_available && i8::from(shift) != 0;
    let eq_active = out.eq_killed
        || query
            .eq_bands
            .iter()
            .take(out.eq_mode.bands().len())
            .any(|gain| !f32::from(*gain).abs().total_cmp(&0.0).is_eq());
    Some(SignalPathSnapshot::from(&PathInputs {
        transport: transport_origin(state, track, hls),
        media: merged_media(state, track, facts, hls),
        source_bit_depth: facts.source_bit_depth,
        source_bitrate_kbps: facts.source_bitrate_kbps.or_else(|| {
            let bps = matching_abr_variant(state, facts, hls)?.bandwidth_bps?;
            u32::try_from(bps / BPS_PER_KBPS).ok()
        }),
        source_format: None,
        source_layout: facts.source_layout,
        loudness_trim_db: None,
        speed: state.speed,
        keylock,
        stretch_active: keylock
            || shifted
            || (state.speed.is_finite() && !state.speed.total_cmp(&1.0).is_eq()),
        stretch_backend: out.stretch_backend,
        eq_active,
        fx_active: false,
        limiter_active: false,
        crossfade_active: false,
        decoder_resampler: facts.decoder_resampler,
        playback_resampler: facts.playback_resampler,
        os_resampler_active: None,
        device: DeviceStage {
            name: out.device_name.clone(),
            sample_rate_hz: out.sample_rate_hz,
            block_frames: out.block_frames,
            channels: out.channels,
            layout: None,
            sample_format: None,
            mode: out.mode.unwrap_or(OutputMode::SharedMixer),
        },
        evidence: PathEvidence::default(),
    }))
}

fn url_path(track: &TrackEntry) -> &str {
    let url = track.url.as_deref().unwrap_or("");
    url.split(['?', '#']).next().unwrap_or(url)
}

fn is_hls(state: &UiState, catalogue: Option<&Playable>, track: &TrackEntry) -> bool {
    let m3u8 = url_path(track).ends_with(".m3u8");
    let choice = catalogue.and_then(|cat| {
        cat.choices
            .iter()
            .find(|ch| track.url.as_deref() == Some(ch.source.as_str()))
    });
    let abr_live = !track.source_changing
        && (state.active_variant.is_some() || !state.abr_variants.is_empty());
    match (track.protocol, choice) {
        (Some(SourceProtocol::Hls), _) => true,
        (Some(SourceProtocol::File), _) => false,
        (None, Some(ch)) => ch.adaptive || m3u8,
        (None, None) => m3u8 || abr_live,
    }
}

fn transport_origin(state: &UiState, track: &TrackEntry, hls: bool) -> TransportOrigin {
    let url = track.url.as_deref().unwrap_or("");
    if hls {
        TransportOrigin::Hls {
            adaptive: !matches!(state.abr_mode, Some(AbrMode::Manual(_))),
        }
    } else if url.starts_with("http://") || url.starts_with("https://") {
        TransportOrigin::RemoteProgressive
    } else {
        TransportOrigin::Local
    }
}

fn parse_variant(v: &VariantInfo) -> (Option<u32>, Option<AudioCodec>, Option<ContainerFormat>) {
    (
        u32::try_from(v.variant_index.get()).ok(),
        v.codecs.as_deref().and_then(AudioCodec::parse_hls_codec),
        v.container.as_deref().and_then(ContainerFormat::parse_mime),
    )
}

fn matching_abr_variant<'state>(
    state: &'state UiState,
    facts: &TrackSignalFacts,
    hls: bool,
) -> Option<&'state VariantInfo> {
    let active = hls.then_some(state.active_variant.as_ref()).flatten()?;
    if !facts.has_generation {
        return Some(active);
    }
    let (idx, codec, _) = parse_variant(active);
    (facts.media.variant_index.is_some()
        && facts.media.variant_index == idx
        && codec.is_none_or(|c| facts.media.codec.is_none_or(|fc| fc == c)))
    .then_some(active)
}

fn merged_media(
    state: &UiState,
    track: &TrackEntry,
    facts: &TrackSignalFacts,
    hls: bool,
) -> MediaInfo {
    let mut media = facts.media.clone();
    let (idx, v_codec, v_cont) =
        matching_abr_variant(state, facts, hls).map_or((None, None, None), parse_variant);
    let cur = (!facts.has_generation)
        .then_some(state.current_variant)
        .flatten()
        .and_then(|i| u32::try_from(i).ok());
    media.variant_index = if hls {
        media.variant_index.or(idx).or(cur)
    } else {
        None
    };
    let ext = (!hls || !facts.has_generation)
        .then(|| {
            Path::new(url_path(track))
                .extension()
                .and_then(|e| e.to_str())
        })
        .flatten();
    media.codec = media
        .codec
        .or(v_codec)
        .or_else(|| ext.and_then(AudioCodec::parse_extension));
    media.container = media
        .container
        .or(v_cont)
        .or_else(|| ext.and_then(ContainerFormat::parse_extension));
    media
}
