use std::num::NonZeroU32;

use ::kithara::{
    effects::GainDb,
    events::TrackId,
    platform::sync::{Arc, Mutex},
    play::{OutputMode as OM, PathInputs, SignalPathStage, TrackSettings, TransportOrigin as TO},
    queue::QueueEvent,
    stream::{AudioCodec as AC, ContainerFormat as CF, MediaInfo},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_test_utils::kithara;

use super::{
    SignalObservation, SignalOutputContext, SignalPathView, applied_eq_active, loaded_track_id,
    project::{EventScope, resampler, shared_device},
};
use crate::{
    analysis::{
        AnalysisEvent as AE, DeckSignalEvent as DSE,
        fixtures::{queue_off, short_wav, track},
    },
    deck::TempoPercent,
    engine::DeckSnapshot,
    mix::MixStrip,
    state::{UiState, apply_event, resync_after_lag},
};

pub(crate) const R44: u32 = 44_100;
pub(crate) const R48: u32 = 48_000;

type SnapCtx<'state> = (&'state UiState, Option<&'state Playable>, Option<TrackId>);
type Dec = Option<(AC, CF, u32)>;
type EmitIn = ((EventScope, Option<TrackId>), Dec, (u32, u32), (bool, bool));

pub(crate) fn base_inputs(exclusive: bool) -> PathInputs {
    use ::kithara::{play::*, signal::*};
    use OM::{ExclusiveDirect as Excl, SharedMixer as Sh};
    let pcm = |domain, bit_depth| PcmRepresentation { domain, bit_depth };
    let i16_opt = exclusive.then_some(pcm(SampleDomain::SignedInt, 16));
    let (mut e, mut evidence) = (StageEvidence::default(), PathEvidence::default());
    if exclusive {
        use AppliedDither as AD;
        use ConversionPreservation as CP;
        (e.graph, e.significant_bits) = (Some(pcm(SampleDomain::Float, 32)), Some(16));
        (e.conversion, e.dither) = (Some(CP::Exact), Some(AD::None));
        (evidence.transport, evidence.loudness, evidence.stretch) = (e, e, e);
        (evidence.eq_fx, evidence.dynamics) = (e, e);
        (evidence.resampling, evidence.output) = (e, e);
    }
    let (c, f, mode) = [(AC::Flac, CF::Flac, Sh), (AC::Pcm, CF::Wav, Excl)][usize::from(exclusive)];
    let (lay, mut device) = (Some(ChannelLayout::STEREO), shared_device());
    (device.name, device.sample_rate_hz) = (Some("dac".into()), Some(R48));
    (device.channels, device.layout) = (Some(2), lay);
    (device.sample_format, device.mode) = (i16_opt, mode);
    let mut media = MediaInfo::default();
    (media.codec, media.container) = (Some(c), Some(f));
    (media.sample_rate, media.channels) = (Some(R48), Some(2));
    let bypass = Some(resampler((R48, R48), true));
    PathInputs {
        media,
        device,
        evidence,
        transport: TO::Local,
        source_bit_depth: Some(16),
        source_bitrate_kbps: None,
        source_format: i16_opt,
        source_layout: lay,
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
    }
}

pub(crate) fn set_path(d: &mut DeckSnapshot, inp: &PathInputs) {
    let snap = ::kithara::play::SignalPathSnapshot::from(inp);
    (d.signal_path_view, d.signal_path) = (SignalPathView::from(Some(&snap)), Some(snap));
}

pub(crate) fn stamp_shared(d: &mut DeckSnapshot) {
    set_path(d, &base_inputs(false));
}

pub(crate) fn fixture_deck(letter: &'static str, idx: usize, loaded: bool) -> DeckSnapshot {
    let (e, def) = (UiState::empty(), TrackSettings::default());
    let mut d = build_snap((&e, None, None), &[], def, (OM::SharedMixer, false));
    (d.letter, d.strip) = (letter, MixStrip::new(idx, 2));
    if loaded {
        stamp_shared(&mut d);
    }
    d
}

fn build_snap(ctx: SnapCtx<'_>, eq: &[GainDb], cfg: TrackSettings, m: (OM, bool)) -> DeckSnapshot {
    let (mut dev, mut out) = (shared_device(), SignalOutputContext::default());
    (dev.mode, dev.channels, dev.sample_rate_hz) = (m.0, Some(2), Some(R48));
    (out.active_track, out.device, out.eq_active) = (ctx.2, Some(dev), m.1);
    let b = DeckSnapshot::builder().id(::kithara::host::DeckId::allocate().expect("id"));
    let b = b.letter("a").strip(MixStrip::new(0, 1));
    let b = b.eq_bands(eq.to_vec()).tempo(TempoPercent::DEFAULT);
    let b = b.synced(false).settings(cfg);
    let b = b.warp_controls_available(true).signal_output(&out);
    b.state(ctx.0).maybe_catalogue(ctx.1).build()
}

fn emit(st: &Mutex<UiState>, ((sc, cur), d, (r0, r1), (f0, f1)): EmitIn) {
    use ::kithara::audio::{PlaybackResamplerKind as PK, ResamplerKind as RK, *};
    let post = |e| SignalObservation::observe_in(st, &e, sc, cur);
    if let Some((codec, container, sample_rate)) = d {
        let a = st.lock().active_variant.clone();
        let variant = a.and_then(|x| u32::try_from(x.variant_index.get()).ok());
        post(AE::Decoder(DecoderEvent::DecoderChanged {
            sample_rate,
            variant,
            backend: DecoderBackend::Symphonia,
            codec: Some(codec),
            container: Some(container),
            channels: 2,
            bit_depth: Some(16),
            bitrate: None,
            cause: DecoderChangeCause::Initial,
            base_offset: 0,
            duration: None,
            gapless: None,
        }));
    }
    let on = r0 != r1;
    if f0 {
        post(AE::Decoder(DecoderEvent::ResamplerConfigured {
            backend: [RK::None, RK::Rubato][usize::from(on)],
            input_rate: r0,
            output_rate: r1,
            channels: 2,
            bypassed: !on,
        }));
    }
    if f1 {
        post(AE::Audio(AudioEvent::PlaybackResamplerConfigured {
            backend: [PK::None, PK::Rubato][usize::from(on)],
            host_sample_rate: r1,
            source_sample_rate: r0,
            active: on,
        }));
    }
}

fn check_t0(d: &DeckSnapshot, (o, v, c, hz): &(TO, Option<u32>, AC, u32)) -> bool {
    let s0 = &d.signal_path.as_ref().expect("path").stages[0];
    matches!(
        s0,
        SignalPathStage::TransportAndCodec { origin, variant_index, codec, sample_rate_hz, .. }
        if origin == o && variant_index == v && *codec == Some(*c) && *sample_rate_hz == Some(*hz)
    )
}

#[kithara::test(native, tokio)]
async fn live_signal_projection_tracks_resampling_route_abr_dsp_and_catalogue(short_wav: String) {
    use ::kithara::{abr::*, audio::AudioEvent, host::*, play::*, signal::*};
    assert_eq!(SignalPathView::from(None), SignalPathView::default());
    assert!(fixture_deck("b", 1, true).signal_path.is_some());
    let sr = SessionSampleRate::new(None, R48);
    let s0 = SignalOutputContext::new(&OutputDeviceSnapshot::default(), sr, StretchKind::default());
    let d0 = s0.device.expect("device");
    assert!(d0.sample_rate_hz.is_none() && d0.block_frames.is_none());
    let (host, q) = queue_off().await;
    let state = Mutex::new(UiState::new(&q));
    let on = |id, o, ev| apply_event(&ev, (Some(id), o), &q, &state);
    let q_ev = |id, ev| on(id, 0, AE::Queue(ev));
    let (def, both) = (TrackSettings::default(), (true, true));
    let (sh_flat, sh_eq) = ((OM::SharedMixer, false), (OM::SharedMixer, true));
    let snap = |id, c, eq: &[GainDb], m| build_snap((&state.lock(), c, id), eq, def, m);
    let sh = |id| snap(id, None, &[], sh_flat);
    let status = |id, idx: usize| sh(id).signal_path_view.stages[idx].status;
    let verdict = |id, eq: &[GainDb], m| snap(id, None, eq, m).signal_path_view.verdict;
    assert!(!applied_eq_active(&q) && sh(loaded_track_id(&q)).signal_path.is_none());
    let hls_url = "https://example.test/live.m3u8";
    let flac_url = "https://example.test/direct.flac";
    let (id, _) = track(&host, 1, &short_wav).await;
    let (t2, _) = track(&host, 2, &short_wav).await;
    let sync_urls = || {
        let mut st = state.lock();
        st.tracks[0].url = Some(hls_url.into());
        if let Some(t) = st.tracks.get_mut(1) {
            t.url = Some(flac_url.into());
        }
    };
    q_ev(id, QueueEvent::TrackAdded { id, index: 0 });
    sync_urls();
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
    let (cur, c2, sc1) = (Some(id), Some(t2), (Some(id), 10, false));
    let flac48 = Some((AC::Flac, CF::Flac, R48));
    let media = |sc, c, d, r, f| emit(&state, ((sc, c), d, r, f));
    media(sc1, cur, Some((AC::AacLc, CF::Fmp4, R48)), (R44, R48), both);
    let active = sh(cur);
    let hls_a = (TO::Hls { adaptive: true }, Some(0), AC::AacLc, R44);
    assert!(status(cur, 1) == "UNVERIFIED" && status(cur, 5) == "ACTIVE");
    let det = &active.signal_path_view.stages[5].detail;
    assert!(det.contains("44.1 kHz -> 48.0 kHz") && check_t0(&active, &hls_a));
    set_abr(AbrMode::manual(1), 1, Some(900_000), "flac", "audio/flac");
    let hls_m = (TO::Hls { adaptive: false }, Some(0), AC::AacLc, R44);
    assert!(check_t0(&sh(cur), &hls_m) && status(cur, 5) == "ACTIVE");
    for flags in [(false, false), (true, false), (false, true)] {
        media(sc1, cur, flac48, (R48, R48), flags);
        assert_eq!(status(cur, 5), "UNVERIFIED");
    }
    let sp = AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(R48).expect("rate"));
    on(id, 10, AE::Audio(AudioEvent::FormatDetected { spec: sp }));
    media(sc1, cur, None, (R48, R48), (true, false));
    assert!(verdict(cur, &[], sh_flat) == "SHARED" && status(cur, 5) == "BYPASSED");
    assert_eq!(verdict(cur, &[GainDb::from(4.0); 3], sh_flat), "SHARED");
    let eq_s = snap(cur, None, &[], sh_eq);
    let alt_eq = SignalPathVerdict::Altered(vec![AlterationReason::EqOrEffects]);
    assert_eq!(eq_s.signal_path.and_then(|p| p.verdict), Some(alt_eq));
    let pitch = WarpControls::builder().pitch(Pitch::HELD).build();
    let held = TrackSettings::builder().controls(pitch).build();
    let hv = build_snap((&state.lock(), None, cur), &[], held, sh_flat);
    assert_eq!(hv.signal_path_view.verdict, "ALTERED");
    q_ev(t2, QueueEvent::TrackAdded { id: t2, index: 1 });
    sync_urls();
    media((c2, 20, false), cur, flac48, (R48, R48), both);
    assert_eq!(state.lock().signal.tracks[&id].media.codec, Some(AC::Flac));
    let mk = |u: &str, adaptive| PlaybackChoice {
        adaptive,
        source: u.parse().expect("u"),
        headers: ::kithara::net::Headers::default(),
        label: String::new(),
    };
    let mut cat = Playable::new(flac_url.into());
    cat.choices = vec![mk(hls_url, true), mk(flac_url, false)];
    let (xfade, from, to) = (CrossfadeSettings::default(), SlotId::new(0), SlotId::new(1));
    let out_item = ItemRole::Outgoing(TrackRef::new(id, from, Arc::from(hls_url)));
    let e1 = AE::Engine(EngineEvent::CrossfadeCompleted { from, to });
    let e2 = AE::Player(PlayerEvent::ItemDidPlayToEnd { item: out_item });
    for done in [e1, e2] {
        q_ev(t2, QueueEvent::CrossfadeStarted { settings: xfade });
        q_ev(t2, QueueEvent::CurrentTrackChanged { id: c2 });
        let xv = sh(c2).signal_path_view;
        assert!(xv.verdict == "ALTERED" && xv.stages[4].detail == "Crossfade active");
        on(id, 0, done);
        assert!(verdict(c2, &[], sh_flat) == "SHARED" && status(c2, 4) == "UNVERIFIED");
    }
    let prog_t0 = (TO::RemoteProgressive, None, AC::Flac, R48);
    assert!(check_t0(&snap(c2, Some(&cat), &[], sh_flat), &prog_t0));
    state.lock().tracks[1].protocol = Some(SourceProtocol::Hls);
    let mp3_44 = Some((AC::Mp3, CF::MpegAudio, R48));
    let sig = |e| SignalObservation::observe_in(&state, &AE::Signal(e), (c2, 0, false), c2);
    media((c2, 21, true), c2, mp3_44, (R44, R48), (true, false));
    assert!(check_t0(&sh(c2), &prog_t0) && verdict(c2, &[], sh_flat) == "SHARED");
    sig(DSE::SourceRestored(t2));
    media((c2, 21, false), c2, None, (R44, R48), (false, true));
    assert!(check_t0(&sh(c2), &prog_t0) && status(c2, 5) == "BYPASSED");
    media((c2, 22, true), c2, mp3_44, (R44, R48), both);
    sig(DSE::SourceCommitted(t2));
    let mp3_t0 = (TO::RemoteProgressive, None, AC::Mp3, R44);
    assert!(check_t0(&sh(c2), &mp3_t0) && verdict(c2, &[], sh_flat) == "ALTERED");
    let rc = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    on(t2, 0, AE::Session(rc));
    let ex = (OM::ExclusiveDirect, false);
    assert!(status(cur, 5) == "UNVERIFIED" && verdict(cur, &[], ex) == "UNVERIFIED");
    assert_eq!(sh(c2).signal_path_view.stages[5].detail, "Active");
    resync_after_lag(&q, &state);
    sync_urls();
    media((c2, 23, true), c2, mp3_44, (R44, R48), (true, false));
    assert!(state.lock().signal.tracks.is_empty() && verdict(c2, &[], sh_flat) == "SHARED");
    sig(DSE::SourceRestored(t2));
    media((c2, 23, false), c2, None, (R44, R48), (false, true));
    assert!(verdict(c2, &[], sh_flat) == "SHARED" && status(c2, 5) == "UNVERIFIED");
    host.close().await;
}
