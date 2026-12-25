use std::{collections::BTreeMap, num::NonZeroU32, path::Path};

use kithara::{
    audio::{AudioEvent, DecoderEvent},
    effects::GainDb,
    events::TrackId,
    host::{OutputDeviceSnapshot, SessionSampleRate},
    platform::sync::Mutex,
    play::{
        CrossfadeLength, DeviceStage, ItemRole, OutputMode, PathEvidence, PathInputs, Pitch,
        PlayerEvent, ResamplerStage, SessionEvent, SignalPathSnapshot, SourceProtocol,
        StretchBackendKind, StretchKind, TrackSettings, TransportOrigin,
    },
    queue::{QueueEvent, TrackEntry},
    signal::ChannelLayout,
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};

use crate::{analysis::AnalysisEvent, deck::EqMode, engine::StreamView, state::UiState};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalOutputContext {
    pub(crate) eq_mode: EqMode,
    pub(crate) mode: Option<OutputMode>,
    pub(crate) device_name: Option<String>,
    pub(crate) stretch_backend: Option<StretchBackendKind>,
    pub(crate) channels: Option<u16>,
    pub(crate) block_frames: Option<u32>,
    pub(crate) sample_rate_hz: Option<u32>,
    pub(crate) eq_killed: bool,
    pub(crate) tempo_bpm: f64,
}

impl SignalOutputContext {
    pub(crate) fn new(
        device: &OutputDeviceSnapshot,
        sample_rate: SessionSampleRate,
        block_frames: Option<NonZeroU32>,
        backend: StretchKind,
    ) -> Self {
        const BUNGEE_ID: u8 = 2;
        let blocked = device.active.is_none()
            && device.reroute_reason.is_some()
            && sample_rate.measured.is_none();
        let active = device.active.as_ref();
        Self {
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
            sample_rate_hz: sample_rate.measured.filter(|hz| !blocked && *hz > 0),
            eq_killed: false,
            tempo_bpm: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Fade {
    Armed(CrossfadeLength),
    Live(TrackId, CrossfadeLength, Option<f64>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct TrackSignalFacts {
    pub(crate) media: MediaInfo,
    pub(crate) decoder_resampler: Option<ResamplerStage>,
    pub(crate) playback_resampler: Option<ResamplerStage>,
    pub(crate) source_bit_depth: Option<u16>,
    pub(crate) source_bitrate_kbps: Option<u32>,
    pub(crate) source_layout: Option<ChannelLayout>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SignalObservation {
    pub(crate) tracks: BTreeMap<TrackId, TrackSignalFacts>,
    pub(crate) crossfade: Option<Fade>,
}

impl SignalObservation {
    pub(crate) fn retain_tracks(&mut self, tracks: &[TrackEntry]) {
        self.tracks
            .retain(|id, _| tracks.iter().any(|track| track.id == *id));
    }

    pub(crate) fn sync_crossfade(&mut self, cur: Option<TrackId>, pos: f64) {
        if let Some(Fade::Live(id, len, origin)) = self.crossfade {
            self.crossfade = if cur == Some(id) {
                let start = origin.unwrap_or(pos);
                (pos >= start).then_some(Fade::Live(id, len, Some(start)))
            } else {
                None
            };
        }
    }

    fn clear_route_facts(&mut self) {
        for facts in self.tracks.values_mut() {
            facts.decoder_resampler = None;
            facts.playback_resampler = None;
        }
        self.crossfade = None;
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
            AnalysisEvent::Queue(QueueEvent::CrossfadeStarted { settings })
                if !settings.duration.is_zero() =>
            {
                state.lock().signal.crossfade = Some(Fade::Armed(settings.duration));
            }
            AnalysisEvent::Queue(QueueEvent::CurrentTrackChanged { id }) => {
                let mut st = state.lock();
                st.signal.crossfade = match (st.signal.crossfade, *id) {
                    (Some(Fade::Armed(len)), Some(t)) => Some(Fade::Live(t, len, None)),
                    _ => None,
                };
            }
            AnalysisEvent::Queue(QueueEvent::QueueEnded)
            | AnalysisEvent::Player(
                PlayerEvent::ItemDidPlayToEnd {
                    item: ItemRole::Outgoing(_),
                }
                | PlayerEvent::ItemDidFail {
                    item: ItemRole::Outgoing(_),
                    ..
                },
            ) => state.lock().signal.crossfade = None,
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
                let mut media = MediaInfo::default();
                media.channels = (*channels > 0).then_some(*channels);
                media.codec = *codec;
                media.container = *container;
                media.sample_rate = (*sample_rate > 0).then_some(*sample_rate);
                media.variant_index = *variant;
                entry.media = media;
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
                entry.source_layout = Some(spec.layout);
                entry.media.sample_rate = Some(spec.sample_rate.get());
                if spec.channels() > 0 {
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
    pub(crate) eq_bands: &'deck [GainDb],
    pub(crate) output: &'deck SignalOutputContext,
    pub(crate) state: &'deck UiState,
    pub(crate) stream: &'deck StreamView,
    pub(crate) settings: TrackSettings,
    pub(crate) warp_controls_available: bool,
}

pub(crate) fn project_deck_signal_path(query: &DeckSignalQuery<'_>) -> Option<SignalPathSnapshot> {
    const BPS_PER_KBPS: u64 = 1_000;
    let state = query.state;
    let track = state
        .current_track_index
        .and_then(|idx| state.tracks.get(idx))?;
    let default_facts = TrackSignalFacts::default();
    let facts = state.signal.tracks.get(&track.id).unwrap_or(&default_facts);
    let pitch = query.settings.controls().pitch();
    let keylock = query.warp_controls_available && pitch.keylock();
    let shift = query.warp_controls_available
        && match pitch {
            Pitch::Vinyl { shift } | Pitch::Held { shift } => i8::from(shift) != 0,
        };
    let out = query.output;
    let eq_active = out.eq_killed
        || query
            .eq_bands
            .iter()
            .take(out.eq_mode.bands().len())
            .any(|gain| !f32::from(*gain).abs().total_cmp(&0.0).is_eq());
    Some(SignalPathSnapshot::from(&PathInputs {
        transport: transport_origin(state, query.stream, track),
        media: merged_media(state, query.stream, track, facts),
        source_bit_depth: facts.source_bit_depth,
        source_bitrate_kbps: facts.source_bitrate_kbps.or_else(|| {
            let bps = state.active_variant.as_ref()?.bandwidth_bps?;
            u32::try_from(bps / BPS_PER_KBPS).ok()
        }),
        source_format: None,
        source_layout: facts.source_layout,
        loudness_trim_db: None,
        speed: state.speed,
        keylock,
        stretch_active: keylock
            || shift
            || (state.speed.is_finite() && !state.speed.total_cmp(&1.0).is_eq()),
        stretch_backend: out.stretch_backend,
        eq_active,
        fx_active: false,
        limiter_active: false,
        crossfade_active: crossfade_is_active(state, track.id, out.tempo_bpm),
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

fn crossfade_is_active(state: &UiState, track_id: TrackId, tempo_bpm: f64) -> bool {
    const DEFAULT_BPM: f64 = 120.0;
    const SECS_PER_BAR_BPM: f64 = 240.0;
    match state.signal.crossfade {
        None => false,
        Some(Fade::Armed(_)) => true,
        Some(Fade::Live(id, length, origin)) => {
            let bpm = if tempo_bpm > 0.0 {
                tempo_bpm
            } else {
                DEFAULT_BPM
            };
            let dur = match length {
                CrossfadeLength::Seconds(secs) => f64::from(secs),
                CrossfadeLength::Bars(bars) => f64::from(bars.get()) * SECS_PER_BAR_BPM / bpm,
            };
            id == track_id
                && dur > 0.0
                && origin.is_none_or(|start| (0.0..dur).contains(&(state.position - start)))
        }
    }
}

fn url_path(track: &TrackEntry) -> &str {
    let url = track.url.as_deref().unwrap_or("");
    url.split(['?', '#']).next().unwrap_or(url)
}

fn transport_origin(state: &UiState, stream: &StreamView, track: &TrackEntry) -> TransportOrigin {
    let url = track.url.as_deref().unwrap_or("");
    if track.protocol == Some(SourceProtocol::Hls)
        || !state.abr_variants.is_empty()
        || stream.auto_available
        || url_path(track).ends_with(".m3u8")
    {
        TransportOrigin::Hls {
            adaptive: stream.is_auto,
        }
    } else if url.starts_with("http://") || url.starts_with("https://") {
        TransportOrigin::RemoteProgressive
    } else {
        TransportOrigin::Local
    }
}

fn merged_media(
    state: &UiState,
    stream: &StreamView,
    track: &TrackEntry,
    facts: &TrackSignalFacts,
) -> MediaInfo {
    let mut media = facts.media.clone();
    let active = state.active_variant.as_ref();
    let active_idx = active.and_then(|v| u32::try_from(v.variant_index.get()).ok());
    let active_codec = active
        .and_then(|v| v.codecs.as_deref())
        .and_then(AudioCodec::parse_hls_codec);
    if active_idx.is_some() && active_idx != media.variant_index {
        media.variant_index = active_idx;
        media.codec = active_codec.or(media.codec);
    }
    let cur = stream.current.and_then(|idx| u32::try_from(idx).ok());
    media.variant_index = media.variant_index.or(active_idx).or(cur);
    let mime = active.and_then(|v| v.container.as_deref());
    let ext = Path::new(url_path(track))
        .extension()
        .and_then(|e| e.to_str());
    media.codec = media
        .codec
        .or(active_codec)
        .or_else(|| ext.and_then(AudioCodec::parse_extension));
    media.container = media
        .container
        .or_else(|| mime.and_then(ContainerFormat::parse_mime))
        .or_else(|| ext.and_then(ContainerFormat::parse_extension));
    media
}
