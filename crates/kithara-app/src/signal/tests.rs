use std::num::NonZeroU32;

use ::kithara::{
    abr::{AbrMode, VariantDuration, VariantIndex, VariantInfo},
    audio::{
        AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent, PlaybackResamplerKind as PK,
        ResamplerKind as RK,
    },
    effects::GainDb,
    events::TrackId,
    host::{DeckId, OutputDeviceSnapshot as ODS, SessionSampleRate as SSR},
    net::Headers,
    platform::sync::{Arc, Mutex},
    play::{
        AlterationReason as AR, AppliedDither as AD, ConversionPreservation as CP,
        CrossfadeSettings, EngineEvent, ItemRole, OutputMode as OM, PathEvidence, PathInputs,
        PcmRepresentation, Pitch, PlayerEvent, ResamplerStage, RouteChangeReason, RouteDescription,
        SessionEvent, SignalPathSnapshot as SPS, SignalPathStage, SignalPathVerdict as SPV, SlotId,
        StageEvidence, StretchKind, TrackRef, TrackSettings, TransportOrigin as TO, WarpControls,
    },
    queue::QueueEvent,
    signal::{AudioSpec, ChannelLayout, SampleDomain},
    stream::{AudioCodec as AC, ContainerFormat as CF, MediaInfo},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_test_utils::kithara;
use url::Url;

use super::{SignalOutputContext, SignalPathView, loaded_track_id, project::shared_device};
use crate::{
    analysis::{
        AnalysisEvent as AE,
        fixtures::{queue_off, track},
    },
    deck::{EqMode as EM, TempoPercent},
    engine::DeckSnapshot,
    mix::MixStrip,
    pools::AppQueueControl,
    state::{UiState, apply_event, resync_after_lag},
};

pub(crate) const R44: u32 = 44_100;
pub(crate) const R48: u32 = 48_000;
pub(crate) const STAGES: f64 = 7.0;
const BIT_16: u16 = 16;
const BIT_32: u16 = 32;
const BLOCK_256: u32 = 256;
const STEREO: u16 = 2;

type SnapCtx<'state> = (&'state UiState, Option<&'state Playable>, Option<TrackId>);
type FeedCtx<'state> = (&'state AppQueueControl, &'state Mutex<UiState>);
type Dec = Option<(AC, CF, u32)>;

pub(crate) const fn resamp_stage(src: u32, dst: u32, off: bool) -> Option<ResamplerStage> {
    Some(ResamplerStage {
        input_rate_hz: Some(src),
        output_rate_hz: Some(dst),
        bypassed: Some(off),
    })
}

const fn pcm(domain: SampleDomain, bit_depth: u16) -> PcmRepresentation {
    PcmRepresentation { domain, bit_depth }
}

pub(crate) fn base_inputs(exclusive: bool) -> PathInputs {
    let i16_opt = exclusive.then_some(pcm(SampleDomain::SignedInt, BIT_16));
    let (mut e, mut evidence) = (StageEvidence::default(), PathEvidence::default());
    if exclusive {
        (e.graph, e.significant_bits) = (Some(pcm(SampleDomain::Float, BIT_32)), Some(BIT_16));
        (e.conversion, e.dither) = (Some(CP::Exact), Some(AD::None));
        (evidence.transport, evidence.loudness, evidence.stretch) = (e, e, e);
        (evidence.eq_fx, evidence.dynamics) = (e, e);
        (evidence.resampling, evidence.output) = (e, e);
    }
    use OM::{ExclusiveDirect as Excl, SharedMixer as Shared};
    let c = if exclusive { AC::Pcm } else { AC::Flac };
    let f = if exclusive { CF::Wav } else { CF::Flac };
    let mode = if exclusive { Excl } else { Shared };
    let mut device = shared_device();
    (device.name, device.sample_rate_hz) = (Some("dac".into()), Some(R48));
    (device.block_frames, device.channels) = (Some(BLOCK_256), Some(STEREO));
    (device.layout, device.sample_format, device.mode) =
        (Some(ChannelLayout::STEREO), i16_opt, mode);
    let mut media = MediaInfo::default();
    (media.codec, media.container) = (Some(c), Some(f));
    (media.sample_rate, media.channels) = (Some(R48), Some(STEREO));
    let bypass = resamp_stage(R48, R48, true);
    PathInputs {
        transport: TO::Local,
        media,
        source_bit_depth: Some(BIT_16),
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
        device,
        evidence,
    }
}

pub(crate) fn stamp_shared_path(d: &mut DeckSnapshot) {
    let snap = SPS::from(&base_inputs(false));
    (d.signal_path_view, d.signal_path) = (SignalPathView::from(Some(&snap)), Some(snap));
}

pub(crate) fn fixture_deck(letter: &'static str, idx: usize, loaded: bool) -> DeckSnapshot {
    let (empty, sh3) = (UiState::empty(), (OM::SharedMixer, EM::ThreeBand));
    let mut d = build_snap((&empty, None, None), &[], TrackSettings::default(), sh3);
    (d.letter, d.strip) = (letter, MixStrip::new(idx, STEREO.into()));
    if loaded {
        stamp_shared_path(&mut d);
    }
    d
}

fn build_snap(ctx: SnapCtx<'_>, eq: &[GainDb], cfg: TrackSettings, m: (OM, EM)) -> DeckSnapshot {
    let mut dev = shared_device();
    (dev.mode, dev.channels, dev.sample_rate_hz) = (m.0, Some(STEREO), Some(R48));
    let mut out = SignalOutputContext::default();
    (out.active_track, out.device, out.eq_mode) = (ctx.2, Some(dev), m.1);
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
        .state(ctx.0)
        .maybe_catalogue(ctx.1)
        .build()
}

fn emit_media(c: FeedCtx<'_>, id: TrackId, dec: Dec, r: (u32, u32), f: (bool, bool)) {
    let (q, st) = c;
    if let Some((codec, container, sample_rate)) = dec {
        let vi = st
            .lock()
            .active_variant
            .as_ref()
            .map(|x| x.variant_index.get());
        let ev = DecoderEvent::DecoderChanged {
            backend: DecoderBackend::Symphonia,
            codec: Some(codec),
            container: Some(container),
            sample_rate,
            channels: STEREO,
            bit_depth: Some(BIT_16),
            bitrate: None,
            cause: DecoderChangeCause::Initial,
            variant: vi.and_then(|n| u32::try_from(n).ok()),
            base_offset: 0,
            duration: None,
            gapless: None,
        };
        apply_event(&AE::Decoder(ev), Some(id), q, st);
    }
    let on = r.0 != r.1;
    let rk = if on { RK::Rubato } else { RK::None };
    let pk = if on { PK::Rubato } else { PK::None };
    if f.0 {
        let ev = DecoderEvent::ResamplerConfigured {
            backend: rk,
            input_rate: r.0,
            output_rate: r.1,
            channels: STEREO,
            bypassed: !on,
        };
        apply_event(&AE::Decoder(ev), Some(id), q, st);
    }
    if f.1 {
        let ev = AudioEvent::PlaybackResamplerConfigured {
            backend: pk,
            host_sample_rate: r.1,
            source_sample_rate: r.0,
            active: on,
        };
        apply_event(&AE::Audio(ev), Some(id), q, st);
    }
}

fn check_t0(d: &DeckSnapshot, (o, v, c, hz): (TO, Option<u32>, AC, u32)) -> bool {
    let s0 = &d.signal_path.as_ref().expect("path").stages[0];
    matches!(
        s0,
        SignalPathStage::TransportAndCodec { origin, variant_index, codec, sample_rate_hz, .. }
        if *origin == o && *variant_index == v && *codec == Some(c) && *sample_rate_hz == Some(hz)
    )
}

#[kithara::test(native, tokio)]
async fn live_signal_projection_tracks_resampling_route_abr_dsp_and_catalogue() {
    const BOOST_DB: f32 = 4.0;
    const DYN: usize = 4;
    const FLAC_BPS: u64 = 900_000;
    const RES: usize = 5;
    let none: Option<&SPS> = None;
    assert_eq!(SignalPathView::from(none), SignalPathView::default());
    let (d0, r0, sk) = (ODS::default(), SSR::new(None, R48), StretchKind::default());
    let unm = SignalOutputContext::new(&d0, r0, None, sk);
    assert!(unm.device.and_then(|d| d.sample_rate_hz).is_none());
    let (host, q) = queue_off().await;
    let state = Mutex::new(UiState::new(&q));
    let ctx = (&q, &state);
    let on = |id, ev| apply_event(&ev, Some(id), &q, &state);
    let q_ev = |id, ev| on(id, AE::Queue(ev));
    let feed = |id, c, f, r: (u32, u32)| emit_media(ctx, id, Some((c, f, r.1)), r, (true, true));
    let (def, sh3) = (TrackSettings::default(), (OM::SharedMixer, EM::ThreeBand));
    let snap = |id, c, eq: &[GainDb], m_em| build_snap((&state.lock(), c, id), eq, def, m_em);
    let sh = |id| snap(id, None, &[], sh3);
    let status = |id, idx: usize| sh(id).signal_path_view.stages[idx].status;
    let verdict = |id, eq: &[GainDb], m_em| snap(id, None, eq, m_em).signal_path_view.verdict;
    assert!(sh(loaded_track_id(&q)).signal_path.is_none());
    let hls_url = "https://example.test/live.m3u8";
    let (id, _) = track(&host, 1, hls_url).await;
    q_ev(id, QueueEvent::TrackAdded { id, index: 0 });
    let previewed = state.lock().current_track_index == Some(0);
    q_ev(id, QueueEvent::CurrentTrackChanged { id: Some(id) });
    assert!(previewed && sh(loaded_track_id(&q)).signal_path.is_none());
    let set_abr = |mode, idx, bps, c: &str, m: &str| {
        let mut st = state.lock();
        st.abr_mode = Some(mode);
        st.active_variant = Some(VariantInfo {
            bandwidth_bps: bps,
            codecs: Some(c.into()),
            container: Some(m.into()),
            name: None,
            duration: VariantDuration::Unknown,
            variant_index: VariantIndex::new(idx),
        });
    };
    set_abr(AbrMode::Auto(None), 0, None, "mp4a.40.2", "audio/mp4");
    let cur = Some(id);
    feed(id, AC::AacLc, CF::Fmp4, (R44, R48));
    let active = sh(cur);
    let a_res = &active.signal_path_view.stages[RES];
    assert_eq!(status(cur, 1), "UNVERIFIED");
    assert!(a_res.status == "ACTIVE" && a_res.detail.contains("44.1 kHz -> 48.0 kHz"));
    let auto_t0 = (TO::Hls { adaptive: true }, Some(0), AC::AacLc, R44);
    assert!(check_t0(&active, auto_t0));
    set_abr(AbrMode::manual(1), 1, Some(FLAC_BPS), "flac", "audio/flac");
    let man_t0 = (TO::Hls { adaptive: false }, Some(0), AC::AacLc, R44);
    assert!(check_t0(&sh(cur), man_t0) && status(cur, RES) == "ACTIVE");
    let flac48 = Some((AC::Flac, CF::Flac, R48));
    for flags in [(false, false), (true, false), (false, true)] {
        emit_media(ctx, id, flac48, (R48, R48), flags);
        assert_eq!(status(cur, RES), "UNVERIFIED");
    }
    let sp = |r| AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(r).expect("rate"));
    let (old, new) = (sp(R44), sp(R48));
    on(id, AE::Audio(AudioEvent::FormatChanged { old, new }));
    emit_media(ctx, id, None, (R48, R48), (true, false));
    assert!(verdict(cur, &[], sh3) == "SHARED" && status(cur, RES) == "BYPASSED");
    let g = GainDb::default();
    let boost = [g, g, g, GainDb::from(BOOST_DB)];
    assert_eq!(verdict(cur, &boost, sh3), "SHARED");
    let v4 = snap(cur, None, &boost, (OM::SharedMixer, EM::FourBand));
    let v4p = v4.signal_path.and_then(|p| p.verdict);
    assert_eq!(v4p, Some(SPV::Altered(vec![AR::EqOrEffects])));
    let pitch = WarpControls::builder().pitch(Pitch::HELD).build();
    let cfg = TrackSettings::builder().controls(pitch).build();
    let held = build_snap((&state.lock(), None, cur), &[], cfg, sh3);
    assert_eq!(held.signal_path_view.verdict, "ALTERED");
    let flac_url = "https://example.test/direct.flac";
    let (t2, _) = track(&host, 2, flac_url).await;
    q_ev(t2, QueueEvent::TrackAdded { id: t2, index: 1 });
    feed(t2, AC::Flac, CF::Flac, (R48, R48));
    assert_eq!(state.lock().signal.tracks[&id].media.codec, Some(AC::Flac));
    let ch = |u, l: &str, adaptive| PlaybackChoice {
        source: Url::parse(u).expect("url"),
        headers: Headers::default(),
        label: l.into(),
        adaptive,
    };
    let mut cat = Playable::new(flac_url.into());
    cat.choices = vec![ch(hls_url, "AUTO", true), ch(flac_url, "FLAC", false)];
    let (xfade, from, to) = (CrossfadeSettings::default(), SlotId::new(0), SlotId::new(1));
    let item = ItemRole::Outgoing(TrackRef::new(id, from, Arc::from(hls_url)));
    let e1 = AE::Engine(EngineEvent::CrossfadeCompleted { from, to });
    let e2 = AE::Player(PlayerEvent::ItemDidPlayToEnd { item });
    for done in [e1, e2] {
        q_ev(t2, QueueEvent::CrossfadeStarted { settings: xfade });
        q_ev(t2, QueueEvent::CurrentTrackChanged { id: Some(t2) });
        let xv = sh(Some(t2)).signal_path_view;
        assert!(xv.verdict == "ALTERED" && xv.stages[DYN].detail == "Crossfade active");
        on(id, done);
        assert!(verdict(Some(t2), &[], sh3) == "SHARED" && status(Some(t2), DYN) == "UNVERIFIED");
    }
    let prog_t0 = (TO::RemoteProgressive, None, AC::Flac, R48);
    assert!(check_t0(&snap(Some(t2), Some(&cat), &[], sh3), prog_t0));
    let (reason, previous_route) = (RouteChangeReason::Unknown, RouteDescription::default());
    let rc = SessionEvent::RouteChanged {
        reason,
        previous_route,
    };
    on(t2, AE::Session(rc));
    let ex3 = (OM::ExclusiveDirect, EM::ThreeBand);
    assert!(status(Some(t2), RES) == "UNVERIFIED" && verdict(Some(t2), &[], ex3) == "UNVERIFIED");
    resync_after_lag(&q, &state);
    assert!(state.lock().signal.tracks.is_empty());
    host.close().await;
}
