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

use super::{SignalOutputContext, SignalPathView, loaded_track_id};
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
    pub(super) const BIT_16: u16 = 16;
    pub(super) const BIT_32: u16 = 32;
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

const fn pcm(domain: SampleDomain, bit_depth: u16) -> PcmRepresentation {
    PcmRepresentation { domain, bit_depth }
}

pub(crate) fn base_inputs(exclusive: bool) -> PathInputs {
    let i16_opt = exclusive.then_some(pcm(SampleDomain::SignedInt, consts::BIT_16));
    let e = if exclusive {
        StageEvidence {
            graph: Some(pcm(SampleDomain::Float, consts::BIT_32)),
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
    let mode = if exclusive {
        OutputMode::ExclusiveDirect
    } else {
        OutputMode::SharedMixer
    };
    let mut media = MediaInfo::from(codec);
    (media.container, media.sample_rate) = (Some(container), Some(consts::R48));
    media.channels = Some(consts::STEREO);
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
            mode,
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
    let cfg = (OutputMode::SharedMixer, EqMode::ThreeBand);
    let mut d = build_snap(
        (&UiState::empty(), None, None),
        &[],
        TrackSettings::default(),
        cfg,
    );
    (d.letter, d.strip) = (letter, MixStrip::new(idx, consts::STEREO.into()));
    if loaded {
        let snap = SignalPathSnapshot::from(&base_inputs(false));
        (d.signal_path_view, d.signal_path) = (SignalPathView::from(Some(&snap)), Some(snap));
    }
    d
}

fn build_snap(
    (state, catalogue, active_track): (&UiState, Option<&Playable>, Option<TrackId>),
    eq: &[GainDb],
    cfg: TrackSettings,
    (mode, eq_mode): (OutputMode, EqMode),
) -> DeckSnapshot {
    let out = SignalOutputContext {
        active_track,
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
    (queue, state): (&AppQueueControl, &Mutex<UiState>),
    id: TrackId,
    media: (AudioCodec, ContainerFormat),
    input_rate: u32,
) {
    let v = state.lock().active_variant.clone();
    let variant = v.and_then(|x| u32::try_from(x.variant_index.get()).ok());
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

#[kithara::test(native, tokio)]
async fn live_signal_projection_tracks_resampling_route_abr_dsp_and_catalogue() {
    use EqMode as EM;
    use OutputMode as OM;
    use consts::{BOOST_DB, DYN_IDX, FLAC_BPS, LOUD_IDX, R44, R48, RES_IDX, T1, T2};
    let none: Option<&SignalPathSnapshot> = None;
    assert_eq!(SignalPathView::from(none), SignalPathView::default());
    let dev = OutputDeviceSnapshot::default();
    let rate = SessionSampleRate::new(None, R48);
    let raw_ctx = SignalOutputContext::new(&dev, rate, None, StretchKind::default());
    assert!(raw_ctx.sample_rate_hz.is_none());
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
    let snap =
        |id, c, eq: &[GainDb], (cfg, m, em)| build_snap((&state.lock(), c, id), eq, cfg, (m, em));
    let sh_c = |id, c| snap(id, c, &[], (def, OM::SharedMixer, EM::ThreeBand));
    let sh = |id| sh_c(id, None);
    let status = |id, idx: usize| sh(id).signal_path_view.stages[idx].status;
    let stage0 = |d: &DeckSnapshot| d.signal_path.as_ref().expect("path").stages[0].clone();
    let is_t0 = |d: &DeckSnapshot, o, v, c| {
        matches!(stage0(d), SignalPathStage::TransportAndCodec { origin, variant_index, codec, .. }
            if origin == o && variant_index == v && codec == Some(c))
    };
    assert!(sh(loaded_track_id(&queue)).signal_path.is_none());
    let hls_url = "https://example.test/live.m3u8";
    let (id, _) = track(&host, T1, hls_url).await;
    q_ev(id, QueueEvent::TrackAdded { id, index: 0 });
    let previewed = state.lock().current_track_index == Some(0);
    q_ev(id, QueueEvent::CurrentTrackChanged { id: Some(id) });
    assert!(previewed && sh(loaded_track_id(&queue)).signal_path.is_none());
    let rung = |idx, bps, codec: &str, mime: &str| VariantInfo {
        bandwidth_bps: bps,
        codecs: Some(codec.into()),
        container: Some(mime.into()),
        name: None,
        duration: VariantDuration::Unknown,
        variant_index: VariantIndex::new(idx),
    };
    let mut st = state.lock();
    st.abr_variants.push(AbrVariant {
        index: 0,
        label: String::new(),
        detail: String::new(),
    });
    st.abr_mode = Some(AbrMode::Auto(None));
    st.active_variant = Some(rung(0, None, "mp4a.40.2", "audio/mp4"));
    drop(st);
    let cur = Some(id);
    feed(id, AudioCodec::AacLc, ContainerFormat::Fmp4, (R44, R48));
    let active = sh(cur);
    let a_res = &active.signal_path_view.stages[RES_IDX];
    assert_eq!(status(cur, LOUD_IDX), "UNVERIFIED");
    assert!(a_res.status == "ACTIVE" && a_res.detail.contains("44.1 kHz -> 48.0 kHz"));
    let hls_auto = TransportOrigin::Hls { adaptive: true };
    assert!(is_t0(&active, hls_auto, Some(0), AudioCodec::AacLc));
    state.lock().abr_mode = Some(AbrMode::manual(1));
    state.lock().active_variant = Some(rung(1, Some(FLAC_BPS), "flac", "audio/flac"));
    let pending = sh(cur);
    assert!(matches!(
        stage0(&pending),
        SignalPathStage::TransportAndCodec {
            origin: TransportOrigin::Hls { adaptive: false },
            variant_index: Some(0),
            codec: Some(AudioCodec::AacLc),
            container: Some(ContainerFormat::Fmp4),
            sample_rate_hz: Some(R44),
            bitrate_kbps: None,
            ..
        }
    ));
    assert_eq!(pending.signal_path_view.stages[RES_IDX].status, "ACTIVE");
    for flags in [(false, false), (true, false), (false, true)] {
        dec(id, AudioCodec::Flac, ContainerFormat::Flac, R48);
        res(id, (R48, R48), flags);
        assert_eq!(status(cur, RES_IDX), "UNVERIFIED");
    }
    let sp = |r| AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(r).expect("rate"));
    let fmt_ev = AudioEvent::FormatChanged {
        old: sp(R44),
        new: sp(R48),
    };
    on(id, AnalysisEvent::Audio(fmt_ev));
    res(id, (R48, R48), (true, false));
    let settled = sh(cur).signal_path_view;
    assert!(settled.verdict == "SHARED" && settled.stages[RES_IDX].status == "BYPASSED");
    let g = GainDb::default();
    let boost = [g, g, g, GainDb::from(BOOST_DB)];
    let v3 = snap(cur, None, &boost, (def, OM::SharedMixer, EM::ThreeBand));
    assert_eq!(v3.signal_path_view.verdict, "SHARED");
    let v4 = snap(cur, None, &boost, (def, OM::SharedMixer, EM::FourBand));
    assert!(
        matches!(v4.signal_path.and_then(|p| p.verdict), Some(SignalPathVerdict::Altered(r)) if r == vec![AlterationReason::EqOrEffects])
    );
    let held_c = WarpControls::builder().pitch(Pitch::HELD).build();
    let held = TrackSettings::builder().controls(held_c).build();
    let vh = snap(cur, None, &[], (held, OM::SharedMixer, EM::ThreeBand));
    assert_eq!(vh.signal_path_view.verdict, "ALTERED");
    let flac_url = "https://example.test/direct.flac";
    let (t2, _) = track(&host, T2, flac_url).await;
    q_ev(t2, QueueEvent::TrackAdded { id: t2, index: 1 });
    feed(t2, AudioCodec::Flac, ContainerFormat::Flac, (R48, R48));
    let c1 = state.lock().signal.tracks[&id].media.codec;
    assert_eq!(c1, Some(AudioCodec::Flac));
    let ch = |u, l: &str, adaptive| PlaybackChoice {
        source: Url::parse(u).expect("url"),
        headers: Headers::default(),
        label: l.into(),
        adaptive,
    };
    let mut cat = Playable::new(flac_url.into());
    cat.choices = vec![ch(hls_url, "AUTO", true), ch(flac_url, "FLAC", false)];
    let xfade = CrossfadeSettings::default();
    q_ev(t2, QueueEvent::CrossfadeStarted { settings: xfade });
    q_ev(t2, QueueEvent::CurrentTrackChanged { id: Some(t2) });
    assert_eq!(status(Some(t2), DYN_IDX), "UNVERIFIED");
    let prog = sh_c(Some(t2), Some(&cat));
    let rem = TransportOrigin::RemoteProgressive;
    assert!(is_t0(&prog, rem, None, AudioCodec::Flac));
    let route = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    on(t2, AnalysisEvent::Session(route));
    assert_eq!(status(Some(t2), RES_IDX), "UNVERIFIED");
    let ex_cfg = (def, OM::ExclusiveDirect, EM::ThreeBand);
    let excl = snap(Some(t2), None, &[], ex_cfg);
    assert!(excl.signal_path_view.unverified && excl.signal_path_view.verdict == "UNVERIFIED");
    host.close().await;
}
