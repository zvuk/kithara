use std::num::NonZeroU32;

use ::kithara::{
    abr::{AbrMode, VariantDuration, VariantIndex, VariantInfo},
    audio::{
        AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent, PlaybackResamplerKind,
        ResamplerKind,
    },
    effects::GainDb,
    events::TrackId,
    host::{DeckId, OutputDeviceSnapshot, SessionSampleRate},
    net::Headers,
    platform::sync::Mutex,
    play::{
        AlterationReason, AppliedDither, ConversionPreservation, CrossfadeSettings, DeviceStage,
        OutputMode, PathEvidence, PathInputs, PcmRepresentation, Pitch, ResamplerStage,
        RouteChangeReason, RouteDescription, SessionEvent, SignalPathSnapshot, SignalPathStage,
        SignalPathVerdict, StageEvidence, StretchKind, TrackSettings, TransportOrigin,
        WarpControls,
    },
    queue::QueueEvent,
    signal::{AudioSpec, ChannelLayout, SampleDomain},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_test_utils::kithara;
use url::Url;

use super::{SignalOutputContext, SignalPathView};
use crate::{
    analysis::{
        AnalysisEvent,
        fixtures::{queue_off, track},
    },
    deck::{EqMode, TempoPercent},
    engine::DeckSnapshot,
    mix::MixStrip,
    pools::AppQueueControl,
    state::{AbrVariant, UiState, apply_event},
};

pub(crate) mod consts {
    pub(super) const F32_PCM: super::PcmRepresentation = super::PcmRepresentation {
        domain: super::SampleDomain::Float,
        bit_depth: 32,
    };
    pub(super) const I16_PCM: super::PcmRepresentation = super::PcmRepresentation {
        domain: super::SampleDomain::SignedInt,
        bit_depth: 16,
    };
    pub(super) const BIT_16: u16 = 16;
    pub(super) const BLOCK_256: u32 = 256;
    pub(super) const BOOST_DB: f32 = 4.0;
    pub(super) const DYN_IDX: usize = 4;
    pub(super) const FLAC_BPS: u64 = 900_000;
    pub(super) const LOUD_IDX: usize = 1;
    pub(crate) const R44: u32 = 44_100;
    pub(crate) const R48: u32 = 48_000;
    pub(super) const RES_IDX: usize = 5;
    pub(crate) const STAGES: f64 = 7.0;
    pub(super) const STEREO: u16 = 2;
    pub(super) const T1: u64 = 1;
    pub(super) const T2: u64 = 2;
}

pub(crate) const fn resamp_stage(src: u32, dst: u32, bypassed: bool) -> Option<ResamplerStage> {
    Some(ResamplerStage {
        input_rate_hz: Some(src),
        output_rate_hz: Some(dst),
        bypassed: Some(bypassed),
    })
}

pub(crate) fn base_inputs(exclusive: bool) -> PathInputs {
    let e = if exclusive {
        StageEvidence {
            graph: Some(consts::F32_PCM),
            significant_bits: Some(consts::BIT_16),
            conversion: Some(ConversionPreservation::Exact),
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        }
    } else {
        StageEvidence::default()
    };
    let bypass = resamp_stage(consts::R48, consts::R48, true);
    let (codec, container) = if exclusive {
        (AudioCodec::Pcm, ContainerFormat::Wav)
    } else {
        (AudioCodec::Flac, ContainerFormat::Flac)
    };
    let mut media = MediaInfo::from(codec);
    media.container = Some(container);
    media.sample_rate = Some(consts::R48);
    media.channels = Some(consts::STEREO);
    let i16_opt = exclusive.then_some(consts::I16_PCM);
    PathInputs {
        transport: TransportOrigin::Local,
        media,
        source_bit_depth: Some(consts::BIT_16),
        source_bitrate_kbps: None,
        source_format: i16_opt,
        source_layout: Some(ChannelLayout::STEREO),
        loudness_trim_db: exclusive.then_some(0.0),
        speed: 1.0,
        keylock: false,
        stretch_active: false,
        stretch_backend: None,
        eq_active: false,
        fx_active: false,
        limiter_active: false,
        crossfade_active: false,
        decoder_resampler: bypass,
        playback_resampler: bypass,
        os_resampler_active: exclusive.then_some(false),
        device: DeviceStage {
            name: Some("dac".into()),
            sample_rate_hz: Some(consts::R48),
            block_frames: Some(consts::BLOCK_256),
            channels: Some(consts::STEREO),
            layout: Some(ChannelLayout::STEREO),
            sample_format: i16_opt,
            mode: if exclusive {
                OutputMode::ExclusiveDirect
            } else {
                OutputMode::SharedMixer
            },
        },
        evidence: PathEvidence {
            transport: e,
            loudness: e,
            stretch: e,
            eq_fx: e,
            dynamics: e,
            resampling: e,
            output: e,
        },
    }
}

pub(crate) fn fixture_deck(letter: &'static str, idx: usize, loaded: bool) -> DeckSnapshot {
    let mut deck = build_snap(
        (&UiState::empty(), None),
        &[],
        TrackSettings::default(),
        (OutputMode::SharedMixer, EqMode::ThreeBand),
    );
    deck.letter = letter;
    deck.strip = MixStrip::new(idx, consts::STEREO.into());
    if loaded {
        let snap = SignalPathSnapshot::from(&base_inputs(false));
        deck.signal_path_view = SignalPathView::from(Some(&snap));
        deck.signal_path = Some(snap);
    }
    deck
}

fn build_snap(
    (state, catalogue): (&UiState, Option<&Playable>),
    eq: &[GainDb],
    cfg: TrackSettings,
    (mode, eq_mode): (OutputMode, EqMode),
) -> DeckSnapshot {
    let out = SignalOutputContext {
        eq_mode,
        mode: Some(mode),
        channels: Some(consts::STEREO),
        sample_rate_hz: Some(consts::R48),
        ..SignalOutputContext::default()
    };
    DeckSnapshot::builder()
        .id(DeckId::allocate().expect("id"))
        .letter("a")
        .strip(MixStrip::new(0, 1))
        .eq_bands(eq.to_vec())
        .tempo(TempoPercent::DEFAULT)
        .synced(false)
        .settings(cfg)
        .warp_controls_available(true)
        .signal_output(out)
        .state(state)
        .maybe_catalogue(catalogue)
        .build()
}

fn emit_decoder(
    ctx: (&AppQueueControl, &Mutex<UiState>),
    id: TrackId,
    media: (AudioCodec, ContainerFormat),
    input_rate: u32,
) {
    let (queue, state) = ctx;
    let variant = state
        .lock()
        .active_variant
        .as_ref()
        .and_then(|v| u32::try_from(v.variant_index.get()).ok());
    let dec_ev = DecoderEvent::DecoderChanged {
        backend: DecoderBackend::Symphonia,
        codec: Some(media.0),
        container: Some(media.1),
        sample_rate: input_rate,
        channels: consts::STEREO,
        bit_depth: Some(consts::BIT_16),
        bitrate: None,
        cause: DecoderChangeCause::Initial,
        variant,
        base_offset: 0,
        duration: None,
        gapless: None,
    };
    apply_event(&AnalysisEvent::Decoder(dec_ev), Some(id), queue, state);
}

fn emit_resamplers(
    ctx: (&AppQueueControl, &Mutex<UiState>),
    id: TrackId,
    (input_rate, output_rate): (u32, u32),
    (send_dec, send_play): (bool, bool),
) {
    use PlaybackResamplerKind as PK;
    use ResamplerKind as RK;
    let (queue, state) = ctx;
    let active = input_rate != output_rate;
    if send_dec {
        let backend = if active { RK::Rubato } else { RK::None };
        let ev = DecoderEvent::ResamplerConfigured {
            backend,
            input_rate,
            output_rate,
            channels: consts::STEREO,
            bypassed: !active,
        };
        apply_event(&AnalysisEvent::Decoder(ev), Some(id), queue, state);
    }
    if send_play {
        let backend = if active { PK::Rubato } else { PK::None };
        let ev = AudioEvent::PlaybackResamplerConfigured {
            backend,
            host_sample_rate: output_rate,
            source_sample_rate: input_rate,
            active,
        };
        apply_event(&AnalysisEvent::Audio(ev), Some(id), queue, state);
    }
}

fn mixed_catalogue(hls_url: &str, flac_url: &str) -> Playable {
    let ch = |u, l: &str, adaptive| PlaybackChoice {
        source: Url::parse(u).expect("url"),
        headers: Headers::default(),
        label: l.into(),
        adaptive,
    };
    let mut playable = Playable::new(flac_url.into());
    playable.choices = vec![ch(hls_url, "AUTO", true), ch(flac_url, "FLAC", false)];
    playable
}

#[kithara::test(native, tokio)]
async fn live_signal_projection_tracks_resampling_route_abr_dsp_and_catalogue() {
    use EqMode as EM;
    use OutputMode as OM;
    use consts::{BOOST_DB, DYN_IDX, FLAC_BPS, LOUD_IDX, R44, R48, RES_IDX, T1, T2};
    let none: Option<&SignalPathSnapshot> = None;
    assert_eq!(SignalPathView::from(none), SignalPathView::default());
    let dev = OutputDeviceSnapshot::default();
    let rate = SessionSampleRate::new(None, R48);
    assert!(
        SignalOutputContext::new(&dev, rate, None, StretchKind::default())
            .sample_rate_hz
            .is_none()
    );
    let (host, queue) = queue_off().await;
    let state = Mutex::new(UiState::new(&queue));
    let on = |id, ev| apply_event(&ev, Some(id), &queue, &state);
    let q_ev = |id, ev| on(id, AnalysisEvent::Queue(ev));
    let dec = |id, c, f, r| emit_decoder((&queue, &state), id, (c, f), r);
    let res = |id, r, flags| emit_resamplers((&queue, &state), id, r, flags);
    let feed = |id, c, f, r: (u32, u32)| {
        dec(id, c, f, r.0);
        res(id, r, (true, true));
    };
    let def = TrackSettings::default();
    let snap = |eq: &[GainDb], cfg, m, em| build_snap((&state.lock(), None), eq, cfg, (m, em));
    let v_of = |eq: &[GainDb], cfg, m, em| snap(eq, cfg, m, em).signal_path_view.verdict;
    let sh_cat = |c| {
        build_snap(
            (&state.lock(), c),
            &[],
            def,
            (OM::SharedMixer, EM::ThreeBand),
        )
    };
    let sh = || sh_cat(None);
    assert!(sh().signal_path.is_none());
    let hls_url = "https://example.test/live.m3u8";
    let (id, _) = track(&host, T1, hls_url).await;
    q_ev(id, QueueEvent::TrackAdded { id, index: 0 });
    assert!(state.lock().current_track_index == Some(0) && sh().signal_path.is_none());
    q_ev(id, QueueEvent::CurrentTrackChanged { id: Some(id) });
    assert!(sh().signal_path.is_none());
    let (l, d) = (String::new(), String::new());
    state.lock().abr_variants.push(AbrVariant {
        index: 0,
        label: l,
        detail: d,
    });
    state.lock().abr_mode = Some(AbrMode::Auto(None));
    feed(id, AudioCodec::AacLc, ContainerFormat::Fmp4, (R44, R48));
    let active = sh();
    let a_view = &active.signal_path_view;
    assert_eq!(a_view.stages[LOUD_IDX].status, "UNVERIFIED");
    assert!(
        a_view.stages[RES_IDX].status == "ACTIVE"
            && a_view.stages[RES_IDX]
                .detail
                .contains("44.1 kHz -> 48.0 kHz")
    );
    assert!(matches!(
        &active.signal_path.as_ref().expect("path").stages[0],
        SignalPathStage::TransportAndCodec {
            origin: TransportOrigin::Hls { adaptive: true },
            codec: Some(AudioCodec::AacLc),
            ..
        }
    ));
    let sp = |r| AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(r).expect("rate"));
    let (old, new) = (sp(R44), sp(R48));
    on(
        id,
        AnalysisEvent::Audio(AudioEvent::FormatChanged { old, new }),
    );
    state.lock().abr_mode = Some(AbrMode::manual(1));
    state.lock().active_variant = Some(VariantInfo {
        bandwidth_bps: Some(FLAC_BPS),
        codecs: Some("flac".into()),
        container: Some("audio/flac".into()),
        name: None,
        duration: VariantDuration::Unknown,
        variant_index: VariantIndex::new(1),
    });
    dec(id, AudioCodec::Flac, ContainerFormat::Flac, R48);
    assert_eq!(sh().signal_path_view.stages[RES_IDX].status, "UNVERIFIED");
    res(id, (R48, R48), (true, false));
    assert_eq!(sh().signal_path_view.stages[RES_IDX].status, "UNVERIFIED");
    dec(id, AudioCodec::Flac, ContainerFormat::Flac, R48);
    res(id, (R48, R48), (false, true));
    assert_eq!(sh().signal_path_view.stages[RES_IDX].status, "UNVERIFIED");
    res(id, (R48, R48), (true, false));
    let settled = sh();
    assert_eq!(settled.signal_path_view.verdict, "SHARED");
    assert_eq!(settled.signal_path_view.stages[RES_IDX].status, "BYPASSED");
    let g = GainDb::default();
    let boost = [g, g, g, GainDb::from(BOOST_DB)];
    assert_eq!(v_of(&boost, def, OM::SharedMixer, EM::ThreeBand), "SHARED");
    let v4 = snap(&boost, def, OM::SharedMixer, EM::FourBand);
    assert!(
        matches!(v4.signal_path.and_then(|p| p.verdict), Some(SignalPathVerdict::Altered(r)) if r == vec![AlterationReason::EqOrEffects])
    );
    let held = TrackSettings::builder()
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build();
    assert_eq!(v_of(&[], held, OM::SharedMixer, EM::ThreeBand), "ALTERED");
    let flac_url = "https://example.test/direct.flac";
    let (t2, _) = track(&host, T2, flac_url).await;
    q_ev(t2, QueueEvent::TrackAdded { id: t2, index: 1 });
    feed(t2, AudioCodec::Flac, ContainerFormat::Flac, (R48, R48));
    let c1 = state.lock().signal.tracks[&id].media.codec;
    assert_eq!(c1, Some(AudioCodec::Flac));
    let cat = mixed_catalogue(hls_url, flac_url);
    let xfade = CrossfadeSettings::default();
    q_ev(t2, QueueEvent::CrossfadeStarted { settings: xfade });
    q_ev(t2, QueueEvent::CurrentTrackChanged { id: Some(t2) });
    assert_eq!(sh().signal_path_view.stages[DYN_IDX].status, "UNVERIFIED");
    let prog = sh_cat(Some(&cat));
    assert!(matches!(
        &prog.signal_path.as_ref().expect("path").stages[0],
        SignalPathStage::TransportAndCodec {
            origin: TransportOrigin::RemoteProgressive,
            variant_index: None,
            codec: Some(AudioCodec::Flac),
            ..
        }
    ));
    let route = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    on(t2, AnalysisEvent::Session(route));
    assert_eq!(sh().signal_path_view.stages[RES_IDX].status, "UNVERIFIED");
    let excl = snap(&[], def, OM::ExclusiveDirect, EM::ThreeBand);
    assert!(excl.signal_path_view.unverified && excl.signal_path_view.verdict == "UNVERIFIED");
    host.close().await;
}
