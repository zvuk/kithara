use std::{cell::Cell, num::NonZeroU32};

use ::kithara::{
    abr::{AbrMode, VariantDuration, VariantIndex, VariantInfo},
    audio::{
        AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent, PlaybackResamplerKind,
        ResamplerKind,
    },
    effects::GainDb,
    events::TrackId,
    host::OutputDeviceSnapshot,
    platform::sync::{Arc, Mutex},
    play::{
        AlterationReason, AppliedDither, ConversionPreservation, CrossfadeSettings, EngineEvent,
        ItemRole, OutputMode as OM, PathEvidence, PathInputs, PcmRepresentation, Pitch,
        PlayerEvent, ResamplerStage, RouteChangeReason, RouteDescription, SessionEvent,
        SessionSampleRate, SignalPathStage, SignalPathVerdict, SlotId, SourceProtocol,
        StageEvidence, StretchKind, TrackRef, TrackSettings, TransportOrigin as TO, WarpControls,
    },
    queue::QueueEvent,
    signal::{AudioSpec, ChannelLayout, SampleDomain},
    stream::{AudioCodec as AC, ContainerFormat as CF, MediaInfo},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_events::{EventBus, EventReceiver, ScopeLabel};
use kithara_test_utils::kithara;

use super::{
    SignalObservation, SignalOutputContext, SignalPathView, StageStatus, VerdictKind,
    applied_eq_active, loaded_track_id,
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
    let pcm = |domain, bit_depth| PcmRepresentation { domain, bit_depth };
    let i16_opt = exclusive.then_some(pcm(SampleDomain::SignedInt, 16));
    let (mut e, mut evidence) = (StageEvidence::default(), PathEvidence::default());
    if exclusive {
        (e.graph, e.significant_bits) = (Some(pcm(SampleDomain::Float, 32)), Some(16));
        (e.conversion, e.dither) = (
            Some(ConversionPreservation::Exact),
            Some(AppliedDither::None),
        );
        (evidence.transport, evidence.loudness, evidence.stretch) = (e, e, e);
        (evidence.eq_fx, evidence.dynamics) = (e, e);
        (evidence.resampling, evidence.output) = (e, e);
    }
    let (c, f, mode) = [
        (AC::Flac, CF::Flac, OM::SharedMixer),
        (AC::Pcm, CF::Wav, OM::ExclusiveDirect),
    ][usize::from(exclusive)];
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

fn catalogue(hls_url: &str, flac_url: &str) -> Playable {
    let choice = |url: &str, adaptive| PlaybackChoice {
        adaptive,
        source: url.parse().expect("the fixture uses an absolute URL"),
        headers: ::kithara::net::Headers::default(),
        label: String::new(),
    };
    let mut cat = Playable::new(flac_url.into());
    cat.choices = vec![choice(hls_url, true), choice(flac_url, false)];
    cat
}

fn set_abr(
    state: &Mutex<UiState>,
    mode: AbrMode,
    index: usize,
    bandwidth_bps: Option<u64>,
    codec: &str,
    container: &str,
) {
    let mut st = state.lock();
    st.abr_mode = Some(mode);
    st.active_variant = Some(VariantInfo {
        bandwidth_bps,
        codecs: Some(codec.into()),
        container: Some(container.into()),
        name: None,
        duration: VariantDuration::Unknown,
        variant_index: VariantIndex::new(index),
    });
}

fn next_seq(seq: &Cell<u64>) -> u64 {
    let n = seq.get() + 1;
    seq.set(n);
    n
}

fn scope(track: Option<TrackId>, origin: u64, changing: bool, seq: u64) -> EventScope {
    EventScope {
        track,
        changing,
        origin,
        seq,
    }
}

fn emit(st: &Mutex<UiState>, seq: &Cell<u64>, ((sc, cur), d, (r0, r1), (f0, f1)): EmitIn) {
    let post = |e| {
        let mut scoped = sc;
        scoped.seq = next_seq(seq);
        SignalObservation::observe_in(st, &e, scoped, cur);
    };
    if let Some((codec, container, sample_rate)) = d {
        let a = st.lock().active_variant.clone();
        let variant = a.and_then(|x| u32::try_from(x.variant_index.get()).ok());
        post(AE::Decoder(decoder_changed(
            codec,
            container,
            sample_rate,
            variant,
        )));
    }
    if f0 {
        post(AE::Decoder(decoder_resampler(r0, r1)));
    }
    if f1 {
        post(AE::Audio(playback_resampler(r0, r1)));
    }
}

fn decoder_changed(
    codec: AC,
    container: CF,
    sample_rate: u32,
    variant: Option<u32>,
) -> DecoderEvent {
    DecoderEvent::DecoderChanged {
        backend: DecoderBackend::Symphonia,
        codec: Some(codec),
        container: Some(container),
        sample_rate,
        channels: 2,
        bit_depth: Some(16),
        bitrate: None,
        cause: DecoderChangeCause::Initial,
        variant,
        base_offset: 0,
        duration: None,
        gapless: None,
    }
}

fn decoder_resampler(input_rate: u32, output_rate: u32) -> DecoderEvent {
    let bypassed = input_rate == output_rate;
    DecoderEvent::ResamplerConfigured {
        backend: [ResamplerKind::Rubato, ResamplerKind::None][usize::from(bypassed)],
        input_rate,
        output_rate,
        channels: 2,
        bypassed,
    }
}

fn playback_resampler(source: u32, host: u32) -> AudioEvent {
    let active = source != host;
    let backend = [PlaybackResamplerKind::None, PlaybackResamplerKind::Rubato];
    AudioEvent::PlaybackResamplerConfigured {
        backend: backend[usize::from(active)],
        host_sample_rate: host,
        source_sample_rate: source,
        active,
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

fn shared_snapshot(state: &Mutex<UiState>, id: TrackId) -> DeckSnapshot {
    build_snap(
        (&state.lock(), None, Some(id)),
        &[],
        TrackSettings::default(),
        (OM::SharedMixer, false),
    )
}

fn check_resamplers(
    deck: &DeckSnapshot,
    decoder: Option<ResamplerStage>,
    playback: Option<ResamplerStage>,
) {
    let path = deck.signal_path.as_ref().expect("the track is loaded");
    let SignalPathStage::Resampling {
        decoder_resampler,
        playback_resampler,
        ..
    } = &path.stages[5]
    else {
        panic!("resampling precedes the output device");
    };
    assert_eq!(
        (*decoder_resampler, *playback_resampler),
        (decoder, playback)
    );
}

#[kithara::test]
fn missing_device_measurements_stay_unknown() {
    let rate = SessionSampleRate::new(None, R48);
    let ctx = SignalOutputContext::new(
        &OutputDeviceSnapshot::default(),
        rate,
        StretchKind::default(),
    );
    let device = ctx.device.expect("the shared output is present");
    assert!(device.sample_rate_hz.is_none() && device.block_frames.is_none());
}

#[kithara::test(native, tokio)]
async fn live_signal_projection_tracks_resampling_route_abr_dsp_and_catalogue(short_wav: String) {
    assert_eq!(SignalPathView::from(None), SignalPathView::default());
    assert!(fixture_deck("b", 1, true).signal_path.is_some());
    let (host, q) = queue_off().await;
    let state = Mutex::new(UiState::new(&q));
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
    let seq = Cell::new(0);
    let next = || next_seq(&seq);
    let on = |id, o, ev| apply_event(&ev, scope(Some(id), o, false, next()), &q, &state);
    let q_ev = |id, ev| on(id, 0, AE::Queue(ev));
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
    set_abr(
        &state,
        AbrMode::Auto(None),
        0,
        None,
        "mp4a.40.2",
        "audio/mp4",
    );
    let (cur, c2, sc1) = (Some(id), Some(t2), scope(Some(id), 10, false, 0));
    let flac48 = Some((AC::Flac, CF::Flac, R48));
    let media = |sc, c, d, r, f| emit(&state, &seq, ((sc, c), d, r, f));
    media(sc1, cur, Some((AC::AacLc, CF::Fmp4, R48)), (R44, R48), both);
    let active = sh(cur);
    let hls_a = (TO::Hls { adaptive: true }, Some(0), AC::AacLc, R44);
    assert!(status(cur, 1) == StageStatus::Unverified && status(cur, 5) == StageStatus::Active);
    let det = &active.signal_path_view.stages[5].detail;
    assert!(det.contains("44.1 kHz -> 48.0 kHz") && check_t0(&active, &hls_a));
    set_abr(
        &state,
        AbrMode::manual(1),
        1,
        Some(900_000),
        "flac",
        "audio/flac",
    );
    let hls_m = (TO::Hls { adaptive: false }, Some(0), AC::AacLc, R44);
    assert!(check_t0(&sh(cur), &hls_m) && status(cur, 5) == StageStatus::Active);
    for flags in [(false, false), (true, false), (false, true)] {
        media(sc1, cur, flac48, (R48, R48), flags);
        assert_eq!(status(cur, 5), StageStatus::Unverified);
    }
    let sp = AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(R48).expect("rate"));
    on(id, 10, AE::Audio(AudioEvent::FormatDetected { spec: sp }));
    media(sc1, cur, None, (R48, R48), (true, false));
    assert_eq!(verdict(cur, &[], sh_flat), VerdictKind::Shared);
    assert_eq!(status(cur, 5), StageStatus::Unverified);
    assert_eq!(
        sh(cur).signal_path_view.stages[5].detail,
        "48.0 kHz / OS unverified"
    );
    assert_eq!(
        verdict(cur, &[GainDb::from(4.0); 3], sh_flat),
        VerdictKind::Shared
    );
    let eq_s = snap(cur, None, &[], sh_eq);
    let alt_eq = SignalPathVerdict::Altered(vec![AlterationReason::EqOrEffects]);
    assert_eq!(eq_s.signal_path.and_then(|p| p.verdict), Some(alt_eq));
    let pitch = WarpControls::builder().pitch(Pitch::HELD).build();
    let held = TrackSettings::builder().controls(pitch).build();
    let hv = build_snap((&state.lock(), None, cur), &[], held, sh_flat);
    assert_eq!(hv.signal_path_view.verdict, VerdictKind::Altered);
    q_ev(t2, QueueEvent::TrackAdded { id: t2, index: 1 });
    sync_urls();
    media(scope(c2, 20, false, 0), cur, flac48, (R48, R48), both);
    assert_eq!(state.lock().signal.tracks[&id].media.codec, Some(AC::Flac));
    let cat = catalogue(hls_url, flac_url);
    let (xfade, from, to) = (CrossfadeSettings::default(), SlotId::new(0), SlotId::new(1));
    let out_item = ItemRole::Outgoing(TrackRef::new(id, from, Arc::from(hls_url)));
    let e1 = AE::Engine(EngineEvent::CrossfadeCompleted { from, to });
    let e2 = AE::Player(PlayerEvent::ItemDidPlayToEnd { item: out_item });
    for done in [e1, e2] {
        q_ev(t2, QueueEvent::CrossfadeStarted { settings: xfade });
        q_ev(t2, QueueEvent::CurrentTrackChanged { id: c2 });
        let xv = sh(c2).signal_path_view;
        assert!(xv.verdict == VerdictKind::Altered && xv.stages[4].detail == "Crossfade active");
        on(id, 0, done);
        assert_eq!(verdict(c2, &[], sh_flat), VerdictKind::Shared);
        assert_eq!(status(c2, 4), StageStatus::Unverified);
    }
    let prog_t0 = (TO::RemoteProgressive, None, AC::Flac, R48);
    assert!(check_t0(&snap(c2, Some(&cat), &[], sh_flat), &prog_t0));
    state.lock().tracks[1].protocol = Some(SourceProtocol::Hls);
    let mp3_44 = Some((AC::Mp3, CF::MpegAudio, R48));
    let sig = |e| on(t2, 0, AE::Signal(e));
    let stage_mp3 = |origin| {
        let staged = scope(c2, origin, true, 0);
        media(staged, c2, mp3_44, (R44, R48), (true, false));
    };
    stage_mp3(21);
    assert!(check_t0(&sh(c2), &prog_t0) && verdict(c2, &[], sh_flat) == VerdictKind::Shared);
    sig(DSE::SourceRestored(t2));
    media(scope(c2, 21, false, 0), c2, None, (R44, R48), (false, true));
    assert!(check_t0(&sh(c2), &prog_t0));
    assert_eq!(status(c2, 5), StageStatus::Unverified);
    assert_eq!(
        sh(c2).signal_path_view.stages[5].detail,
        "48.0 kHz / OS unverified"
    );
    media(scope(c2, 22, true, 0), c2, mp3_44, (R44, R48), both);
    sig(DSE::SourceCommitted(t2));
    let mp3_t0 = (TO::RemoteProgressive, None, AC::Mp3, R44);
    assert!(check_t0(&sh(c2), &mp3_t0) && verdict(c2, &[], sh_flat) == VerdictKind::Altered);
    let rc = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    on(t2, 0, AE::Session(rc));
    let ex = (OM::ExclusiveDirect, false);
    assert_eq!(status(cur, 5), StageStatus::Unverified);
    assert_eq!(verdict(cur, &[], ex), VerdictKind::Unverified);
    assert_eq!(sh(c2).signal_path_view.stages[5].detail, "Active");
    resync_after_lag(&q, &state);
    sync_urls();
    stage_mp3(23);
    assert!(state.lock().signal.tracks.is_empty());
    assert_eq!(verdict(c2, &[], sh_flat), VerdictKind::Shared);
    sig(DSE::SourceRestored(t2));
    media(scope(c2, 23, false, 0), c2, None, (R44, R48), (false, true));
    assert_eq!(verdict(c2, &[], sh_flat), VerdictKind::Shared);
    assert_eq!(status(c2, 5), StageStatus::Unverified);
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn real_event_receiver_preserves_resampler_evidence_across_channels(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let scoped = bus.scoped_labeled(ScopeLabel {
        deck: None,
        track: Some(id),
    });
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::AacLc, CF::Fmp4, R48, None));
    scoped.publish(decoder_resampler(R44, R48));
    scoped.publish(playback_resampler(R48, R48));
    for _ in 0..3 {
        let env = rx
            .try_recv()
            .expect("three events were published before the drain");
        apply_event(&env.event, EventScope::from(&env.meta), &q, &state);
    }
    let decoder = Some(resampler((R44, R48), false));
    let playback = Some(resampler((R48, R48), true));
    let snap = shared_snapshot(&state, id);
    check_resamplers(&snap, decoder, playback);
    let stage = &snap.signal_path_view.stages[5];
    assert_eq!(stage.status, StageStatus::Active);
    assert!(stage.detail.contains("44.1 kHz -> 48.0 kHz"));
    {
        let st = state.lock();
        assert_eq!(st.signal.tracks[&id].media.codec, Some(AC::AacLc));
        assert_eq!(st.signal.tracks[&id].media.sample_rate, Some(R44));
    }
    let origin = scoped.id();
    let observe = |ev, seq| {
        SignalObservation::observe_in(&state, &ev, scope(Some(id), origin, false, seq), Some(id));
    };
    observe(AE::Audio(playback_resampler(R48, R48)), 102);
    observe(AE::Decoder(decoder_resampler(R44, R48)), 101);
    observe(
        AE::Decoder(decoder_changed(AC::AacLc, CF::Fmp4, R48, None)),
        100,
    );
    assert_eq!(state.lock().signal.tracks[&id].media.sample_rate, Some(R44));
    let reordered = shared_snapshot(&state, id);
    check_resamplers(&reordered, decoder, playback);
    assert_eq!(
        reordered.signal_path_view.stages[5].status,
        StageStatus::Active
    );
    observe(
        AE::Decoder(decoder_changed(AC::Flac, CF::Flac, R48, None)),
        110,
    );
    observe(AE::Decoder(decoder_resampler(R44, R48)), 99);
    observe(AE::Audio(playback_resampler(R44, R48)), 102);
    let fresh = shared_snapshot(&state, id);
    check_resamplers(&fresh, None, None);
    assert_eq!(
        fresh.signal_path_view.stages[5].status,
        StageStatus::Unverified
    );
    observe(
        AE::Session(SessionEvent::RouteChanged {
            reason: RouteChangeReason::Unknown,
            previous_route: RouteDescription::default(),
        }),
        120,
    );
    observe(AE::Audio(playback_resampler(R44, R48)), 119);
    check_resamplers(&shared_snapshot(&state, id), None, None);
    observe(AE::Audio(playback_resampler(R48, R48)), 121);
    check_resamplers(&shared_snapshot(&state, id), None, playback);
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn interleaved_outgoing_events_preserve_staged_replacement_across_commit_and_rollback(
    short_wav: String,
) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let seq = Cell::new(0);
    let media = |origin, changing, d, r, f| {
        emit(
            &state,
            &seq,
            ((scope(Some(id), origin, changing, 0), Some(id)), d, r, f),
        );
    };
    let observe = |origin, changing, ev| {
        SignalObservation::observe_in(
            &state,
            &ev,
            scope(Some(id), origin, changing, next_seq(&seq)),
            Some(id),
        );
    };
    let flac48 = Some((AC::Flac, CF::Flac, R48));
    let mp3_48 = Some((AC::Mp3, CF::MpegAudio, R48));
    media(10, false, flac48, (R48, R48), (true, true));
    media(11, true, mp3_48, (R44, R48), (true, false));
    let sp = AudioSpec::stereo(NonZeroU32::new(R48).expect("rate"));
    observe(10, true, AE::Audio(AudioEvent::FormatDetected { spec: sp }));
    observe(
        10,
        true,
        AE::Decoder(DecoderEvent::TransitionHold {
            source_exhausted: false,
        }),
    );
    observe(
        0,
        true,
        AE::Decoder(decoder_changed(AC::AacLc, CF::Fmp4, R48, None)),
    );
    observe(
        9,
        true,
        AE::Decoder(decoder_changed(AC::AacLc, CF::Fmp4, R48, None)),
    );
    {
        let st = state.lock();
        assert_eq!(st.signal.tracks[&id].media.codec, Some(AC::Flac));
        assert_eq!(st.signal.tracks[&id].media.sample_rate, Some(R48));
    }
    observe(0, false, AE::Signal(DSE::SourceRestored(id)));
    observe(11, true, AE::Audio(playback_resampler(R44, R48)));
    {
        let st = state.lock();
        assert_eq!(st.signal.tracks[&id].media.codec, Some(AC::Flac));
        assert_eq!(st.signal.tracks[&id].media.sample_rate, Some(R48));
    }
    let bypass = Some(resampler((R48, R48), true));
    check_resamplers(&shared_snapshot(&state, id), bypass, bypass);
    media(12, true, mp3_48, (R44, R48), (true, false));
    observe(
        10,
        true,
        AE::Audio(AudioEvent::FormatChanged { old: sp, new: sp }),
    );
    observe(
        10,
        true,
        AE::Decoder(DecoderEvent::TransitionHold {
            source_exhausted: false,
        }),
    );
    observe(12, true, AE::Audio(playback_resampler(R48, R48)));
    observe(10, true, AE::Decoder(decoder_resampler(R48, R48)));
    observe(0, false, AE::Signal(DSE::SourceCommitted(id)));
    let snap = shared_snapshot(&state, id);
    check_resamplers(&snap, Some(resampler((R44, R48), false)), bypass);
    {
        let st = state.lock();
        assert_eq!(st.signal.tracks[&id].media.codec, Some(AC::Mp3));
        assert_eq!(st.signal.tracks[&id].media.sample_rate, Some(R44));
    }
    assert_eq!(snap.signal_path_view.stages[5].status, StageStatus::Active);
    observe(
        10,
        false,
        AE::Decoder(decoder_changed(AC::Flac, CF::Flac, R48, None)),
    );
    {
        let st = state.lock();
        assert_eq!(st.signal.tracks[&id].media.codec, Some(AC::Mp3));
        assert_eq!(st.signal.tracks[&id].media.sample_rate, Some(R44));
    }
    host.close().await;
}

#[kithara::test]
fn crossfade_completion_ignores_stale_outgoing_track() {
    let state = Mutex::new(UiState::empty());
    let (from, to) = (TrackId::from(1), TrackId::from(2));
    let post = |event, seq| {
        SignalObservation::observe_in(&state, &event, scope(None, 0, false, seq), Some(from));
    };
    let end = |id| {
        let track = TrackRef::new(id, SlotId::new(0), Arc::from("a.flac"));
        AE::Player(PlayerEvent::ItemDidPlayToEnd {
            item: ItemRole::Outgoing(track),
        })
    };
    let settings = CrossfadeSettings::default();
    post(AE::Queue(QueueEvent::CrossfadeStarted { settings }), 10);
    post(
        AE::Queue(QueueEvent::CurrentTrackChanged { id: Some(to) }),
        11,
    );
    assert!(state.lock().signal.crossfade_active(to));
    assert!(!state.lock().signal.crossfade_active(from));
    post(
        AE::Engine(EngineEvent::CrossfadeCompleted {
            from: SlotId::new(0),
            to: SlotId::new(1),
        }),
        9,
    );
    assert!(state.lock().signal.crossfade_active(to));
    post(end(TrackId::from(99)), 12);
    assert!(state.lock().signal.crossfade_active(to));
    post(end(from), 13);
    assert!(!state.lock().signal.crossfade_active(to));
}
