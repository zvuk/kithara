use std::num::NonZeroU32;

use ::kithara::{
    abr::{AbrMode, VariantDuration, VariantIndex, VariantInfo},
    audio::{
        AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent, PlaybackResamplerKind,
        ResamplerKind,
    },
    effects::GainDb,
    events::TrackId,
    host::OutputDeviceSnapshot,
    platform::sync::Mutex,
    play::{
        AlterationReason, AppliedDither, ConversionPreservation, OutputMode as OM, PathEvidence,
        PathInputs, PcmRepresentation, Pitch, ResamplerStage, RouteChangeReason, RouteDescription,
        SessionEvent, SessionSampleRate, SignalPathStage, SignalPathVerdict, SourceProtocol,
        StageEvidence, StretchKind, TrackSettings, TransportOrigin as TO, WarpControls,
    },
    queue::QueueEvent,
    signal::{AudioSpec, ChannelLayout, SampleDomain},
    stream::{AudioCodec as AC, ContainerFormat as CF, MediaInfo},
};
use kithara_app_library::{Playable, PlaybackChoice};
use kithara_events::{Envelope, EventBus, EventReceiver, ScopeLabel};
use kithara_test_utils::kithara;

use super::{
    SignalOutputContext, SignalPathView, StageStatus, VerdictKind, applied_eq_active,
    loaded_signal_origin,
    project::{resampler, shared_device},
};
use crate::{
    analysis::{
        AnalysisEvent as AE,
        fixtures::{queue_off, short_wav, track},
    },
    deck::TempoPercent,
    engine::DeckSnapshot,
    mix::MixStrip,
    pools::AppQueueControl,
    state::{UiState, apply_event, resync_after_lag},
};

pub(crate) const R44: u32 = 44_100;
pub(crate) const R48: u32 = 48_000;

type Source = (TrackId, u64);
type SnapCtx<'state> = (&'state UiState, Option<&'state Playable>, Option<Source>);
type Dec = Option<(AC, CF, u32)>;
type EmitIn = (Dec, (u32, u32), (bool, bool));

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
    let mut d = build_snap((&e, None, None), &[], def, (OM::SharedMixer, false, R48));
    (d.letter, d.strip) = (letter, MixStrip::new(idx, 2));
    if loaded {
        stamp_shared(&mut d);
    }
    d
}

fn build_snap(
    ctx: SnapCtx<'_>,
    eq: &[GainDb],
    cfg: TrackSettings,
    m: (OM, bool, u32),
) -> DeckSnapshot {
    let (mut dev, mut out) = (shared_device(), SignalOutputContext::default());
    (dev.mode, dev.channels, dev.sample_rate_hz) = (m.0, Some(2), Some(m.2));
    (out.active_source, out.device, out.eq_active) = (ctx.2, Some(dev), m.1);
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

fn scope(bus: &EventBus, id: TrackId) -> EventBus {
    bus.scoped_labeled(ScopeLabel {
        deck: None,
        track: Some(id),
    })
}

fn publish(bus: &EventBus, event: AE) -> Envelope<AE> {
    let mut rx = bus.subscribe::<AE>();
    bus.publish(event);
    rx.try_recv().expect("the subscriber receives the event")
}

fn emit(
    st: &Mutex<UiState>,
    bus: &EventBus,
    current: Option<Source>,
    (d, (r0, r1), (f0, f1)): EmitIn,
) {
    let post = |event| {
        let env = publish(bus, event);
        st.lock()
            .signal
            .observe_media(&env.event, &env.meta, current);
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

fn shared_snapshot(state: &Mutex<UiState>, source: Source) -> DeckSnapshot {
    snapshot_at_host(state, source, R48)
}

fn snapshot_at_host(state: &Mutex<UiState>, source: Source, host: u32) -> DeckSnapshot {
    build_snap(
        (&state.lock(), None, Some(source)),
        &[],
        TrackSettings::default(),
        (OM::SharedMixer, false, host),
    )
}

fn drain_apply(rx: &mut EventReceiver<AE>, n: usize, q: &AppQueueControl, state: &Mutex<UiState>) {
    for _ in 0..n {
        let env = rx.try_recv().expect("queued event");
        apply_event(&env.event, &env.meta, q, state);
    }
}

fn conversion_count(deck: &DeckSnapshot) -> usize {
    let path = deck.signal_path.as_ref().expect("the track is loaded");
    let SignalPathStage::Resampling {
        decoder_resampler,
        playback_resampler,
        ..
    } = &path.stages[5]
    else {
        panic!("resampling precedes the output device");
    };
    [*decoder_resampler, *playback_resampler]
        .into_iter()
        .flatten()
        .filter(|stage| {
            stage.bypassed == Some(false)
                || matches!(
                    (stage.input_rate_hz, stage.output_rate_hz),
                    (Some(input), Some(output)) if input > 0 && output > 0 && input != output
                )
        })
        .count()
}

fn src_reason_count(deck: &DeckSnapshot) -> usize {
    match deck
        .signal_path
        .as_ref()
        .and_then(|path| path.verdict.as_ref())
    {
        Some(SignalPathVerdict::Altered(reasons)) => reasons
            .iter()
            .filter(|reason| **reason == AlterationReason::SampleRateConversion)
            .count(),
        _ => 0,
    }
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
    let (sh_flat, sh_eq) = ((OM::SharedMixer, false, R48), (OM::SharedMixer, true, R48));
    let snap = |id, c, eq: &[GainDb], m| build_snap((&state.lock(), c, id), eq, def, m);
    let sh = |id| snap(id, None, &[], sh_flat);
    let status = |id, idx: usize| sh(id).signal_path_view.stages[idx].status;
    let verdict = |id, eq: &[GainDb], m| snap(id, None, eq, m).signal_path_view.verdict;
    assert!(!applied_eq_active(&q) && sh(loaded_signal_origin(&q)).signal_path.is_none());
    let hls_url = "https://example.test/live.m3u8";
    let flac_url = "https://example.test/direct.flac";
    let (id, _) = track(&host, 1, &short_wav).await;
    let (t2, _) = track(&host, 2, &short_wav).await;
    let bus = EventBus::default();
    let (a, b) = (scope(&bus, id), scope(&bus, t2));
    let on = |event| {
        let env = publish(&bus, event);
        apply_event(&env.event, &env.meta, &q, &state);
    };
    let q_ev = |ev| on(AE::Queue(ev));
    let sync_urls = || {
        let mut st = state.lock();
        st.tracks[0].url = Some(hls_url.into());
        st.tracks[0].protocol = Some(SourceProtocol::Hls);
        if let Some(t) = st.tracks.get_mut(1) {
            t.url = Some(flac_url.into());
            t.protocol = None;
        }
    };
    q_ev(QueueEvent::TrackAdded { id, index: 0 });
    sync_urls();
    let previewed = state.lock().current_track_index == Some(0);
    q_ev(QueueEvent::CurrentTrackChanged { id: Some(id) });
    assert!(previewed && sh(loaded_signal_origin(&q)).signal_path.is_none());
    set_abr(
        &state,
        AbrMode::Auto(None),
        0,
        None,
        "mp4a.40.2",
        "audio/mp4",
    );
    let (cur, c2) = (Some((id, a.id())), Some((t2, b.id())));
    let flac48 = Some((AC::Flac, CF::Flac, R48));
    let media = |bus, c, d, r, f| emit(&state, bus, c, (d, r, f));
    media(&a, cur, Some((AC::AacLc, CF::Fmp4, R48)), (R44, R48), both);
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
        media(&a, cur, flac48, (R48, R48), flags);
        assert_eq!(status(cur, 5), StageStatus::Unverified);
    }
    let sp = AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(R48).expect("rate"));
    let format = publish(&a, AE::Audio(AudioEvent::FormatDetected { spec: sp }));
    apply_event(&format.event, &format.meta, &q, &state);
    media(&a, cur, None, (R48, R48), (true, false));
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
    q_ev(QueueEvent::TrackAdded { id: t2, index: 1 });
    sync_urls();
    media(&b, cur, flac48, (R48, R48), both);
    let hls_flac = (TO::Hls { adaptive: false }, Some(1), AC::Flac, R48);
    assert!(check_t0(&sh(cur), &hls_flac));
    let cat = catalogue(hls_url, flac_url);
    q_ev(QueueEvent::CurrentTrackChanged { id: Some(t2) });
    let prog_t0 = (TO::RemoteProgressive, None, AC::Flac, R48);
    assert!(check_t0(&snap(c2, Some(&cat), &[], sh_flat), &prog_t0));
    state.lock().tracks[1].protocol = Some(SourceProtocol::Hls);
    assert!(check_t0(&snap(c2, Some(&cat), &[], sh_flat), &hls_flac));
    state.lock().tracks[1].protocol = Some(SourceProtocol::File);
    let mp3 = Some((AC::Mp3, CF::MpegAudio, R44));
    let rejected = scope(&bus, t2);
    media(&rejected, c2, mp3, (R44, R48), (true, false));
    assert!(check_t0(&sh(c2), &prog_t0) && verdict(c2, &[], sh_flat) == VerdictKind::Shared);
    media(&rejected, c2, None, (R44, R48), (false, true));
    assert!(check_t0(&sh(c2), &prog_t0));
    assert_eq!(status(c2, 5), StageStatus::Unverified);
    assert_eq!(
        sh(c2).signal_path_view.stages[5].detail,
        "48.0 kHz / OS unverified"
    );
    let replacement = scope(&bus, t2);
    media(&replacement, c2, mp3, (R44, R48), both);
    let c2 = Some((t2, replacement.id()));
    let mp3_t0 = (TO::RemoteProgressive, None, AC::Mp3, R44);
    assert!(check_t0(&sh(c2), &mp3_t0) && verdict(c2, &[], sh_flat) == VerdictKind::Altered);
    let rc = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    on(AE::Session(rc));
    let ex = (OM::ExclusiveDirect, false, R48);
    assert_eq!(status(cur, 5), StageStatus::Unverified);
    assert_eq!(verdict(cur, &[], ex), VerdictKind::Unverified);
    assert_eq!(sh(c2).signal_path_view.stages[5].detail, "Active");
    resync_after_lag(&q, &state);
    sync_urls();
    let pending = scope(&bus, t2);
    media(&pending, c2, mp3, (R44, R48), (true, false));
    check_resamplers(&sh(c2), None, None);
    assert_eq!(verdict(c2, &[], sh_flat), VerdictKind::Shared);
    media(&pending, c2, None, (R44, R48), (false, true));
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
    let scoped = scope(&bus, id);
    let source = (id, scoped.id());
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::AacLc, CF::Fmp4, R48, None));
    scoped.publish(decoder_resampler(R44, R48));
    scoped.publish(playback_resampler(R48, R48));
    for _ in 0..3 {
        let env = rx
            .try_recv()
            .expect("three events were published before the drain");
        apply_event(&env.event, &env.meta, &q, &state);
    }
    let decoder = Some(resampler((R44, R48), false));
    let playback = Some(resampler((R48, R48), true));
    let snap = shared_snapshot(&state, source);
    check_resamplers(&snap, decoder, playback);
    let stage = &snap.signal_path_view.stages[5];
    assert_eq!(stage.status, StageStatus::Active);
    assert!(stage.detail.contains("44.1 kHz -> 48.0 kHz"));
    let expected = (TO::Local, None, AC::AacLc, R44);
    assert!(check_t0(&snap, &expected));
    let observe = |ev, seq| {
        let mut env = publish(&scoped, ev);
        env.meta.seq = seq;
        apply_event(&env.event, &env.meta, &q, &state);
    };
    observe(AE::Audio(playback_resampler(R48, R48)), 102);
    observe(AE::Decoder(decoder_resampler(R44, R48)), 101);
    observe(
        AE::Decoder(decoder_changed(AC::AacLc, CF::Fmp4, R48, None)),
        100,
    );
    let reordered = shared_snapshot(&state, source);
    assert!(check_t0(&reordered, &expected));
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
    let fresh = shared_snapshot(&state, source);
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
    check_resamplers(&shared_snapshot(&state, source), None, None);
    observe(AE::Audio(playback_resampler(R48, R48)), 121);
    check_resamplers(&shared_snapshot(&state, source), None, playback);
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn buffered_same_rate_route_change_preserves_native_rate_mismatch(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let scoped = scope(&bus, id);
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::Flac, CF::Flac, R48, None));
    scoped.publish(decoder_resampler(R44, R48));
    scoped.publish(playback_resampler(R48, R48));
    bus.publish(SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    });
    let first = rx
        .try_recv()
        .expect("four events were published before the drain");
    assert!(matches!(
        first.event,
        AE::Session(SessionEvent::RouteChanged { .. })
    ));
    apply_event(&first.event, &first.meta, &q, &state);
    for _ in 0..3 {
        let env = rx
            .try_recv()
            .expect("four events were published before the drain");
        apply_event(&env.event, &env.meta, &q, &state);
    }
    let snap = shared_snapshot(&state, (id, scoped.id()));
    assert!(check_t0(&snap, &(TO::Local, None, AC::Flac, R44)));
    check_resamplers(&snap, None, None);
    assert_eq!(
        snap.signal_path.as_ref().and_then(|p| p.verdict.clone()),
        Some(SignalPathVerdict::Altered(vec![
            AlterationReason::SampleRateConversion
        ]))
    );
    assert_eq!(snap.signal_path_view.verdict, VerdictKind::Altered);
    assert_eq!(snap.signal_path_view.stages[5].status, StageStatus::Active);
    scoped.publish(playback_resampler(R48, R48));
    let post = rx
        .try_recv()
        .expect("the post-route playback event is queued");
    apply_event(&post.event, &post.meta, &q, &state);
    let after = shared_snapshot(&state, (id, scoped.id()));
    assert!(check_t0(&after, &(TO::Local, None, AC::Flac, R44)));
    assert_eq!(
        after.signal_path.as_ref().and_then(|p| p.verdict.clone()),
        Some(SignalPathVerdict::Altered(vec![
            AlterationReason::SampleRateConversion
        ]))
    );
    let before = state.lock().signal.clone();
    let absent = TrackId::from(99);
    assert!(state.lock().tracks.iter().all(|track| track.id != absent));
    bus.publish(QueueEvent::TrackRemoved { id: absent });
    scope(&bus, absent).publish(decoder_changed(AC::Flac, CF::Flac, R48, None));
    for _ in 0..2 {
        let env = rx.try_recv().expect("the absent-track events are queued");
        apply_event(&env.event, &env.meta, &q, &state);
    }
    assert_eq!(state.lock().signal, before);
    let mut mp4 = base_inputs(false);
    mp4.device.sample_rate_hz = Some(R44);
    mp4.media.sample_rate = Some(R44);
    mp4.media.container = Some(CF::Mp4);
    mp4.decoder_resampler = Some(resampler((R44, R44), true));
    mp4.playback_resampler = Some(resampler((R44, R44), true));
    mp4.media.codec = Some(AC::AacLc);
    let aac = ::kithara::play::SignalPathSnapshot::from(&mp4);
    assert_eq!(
        aac.verdict,
        Some(SignalPathVerdict::Altered(vec![
            AlterationReason::LossyCodec
        ]))
    );
    assert_eq!(
        SignalPathView::from(Some(&aac)).verdict,
        VerdictKind::Altered
    );
    mp4.media.codec = Some(AC::Alac);
    let alac = ::kithara::play::SignalPathSnapshot::from(&mp4);
    assert_eq!(
        SignalPathView::from(Some(&alac)).verdict,
        VerdictKind::Shared
    );
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn replacement_outcomes_select_only_the_accepted_receiver(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let bus = EventBus::default();
    let original = scope(&bus, id);
    let first = scope(&bus, id);
    let second = scope(&bus, id);
    let bypass = Some(resampler((R48, R48), true));
    let converted = Some(resampler((R44, R48), false));
    let flac = (TO::Local, None, AC::Flac, R48);
    let mp3 = (TO::Local, None, AC::Mp3, R44);
    let aac = (TO::Local, None, AC::AacLc, R48);
    for accepted in [&original, &first, &second] {
        let state = Mutex::new(UiState::new(&q));
        let current = (id, accepted.id());
        let snapshot = || shared_snapshot(&state, current);
        let mut rx = bus.subscribe::<AE>();
        original.publish(decoder_changed(AC::Flac, CF::Flac, R48, None));
        original.publish(decoder_resampler(R48, R48));
        first.publish(decoder_changed(AC::Mp3, CF::MpegAudio, R44, None));
        original.publish(playback_resampler(R48, R48));
        first.publish(decoder_resampler(R44, R48));
        second.publish(decoder_changed(AC::AacLc, CF::Fmp4, R48, None));
        second.publish(decoder_resampler(R48, R48));
        first.publish(playback_resampler(R48, R48));
        second.publish(playback_resampler(R48, R48));
        for _ in 0..9 {
            let env = rx.try_recv().expect("queued media");
            state
                .lock()
                .signal
                .observe_media(&env.event, &env.meta, Some(current));
        }
        let expected = if accepted.id() == original.id() {
            &flac
        } else if accepted.id() == first.id() {
            &mp3
        } else {
            &aac
        };
        let decoder = if accepted.id() == first.id() {
            converted
        } else {
            bypass
        };
        assert!(check_t0(&snapshot(), expected));
        check_resamplers(&snapshot(), decoder, bypass);
        let late = publish(&original, AE::Audio(playback_resampler(R48, R48)));
        state
            .lock()
            .signal
            .observe_media(&late.event, &late.meta, Some(current));
        assert!(check_t0(&snapshot(), expected));
        check_resamplers(&snapshot(), decoder, bypass);
    }
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn reopened_track_uses_new_facts_after_queue_events_drain_first(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let (other, _) = track(&host, 2, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let a = scope(&bus, id);
    let reopened = scope(&bus, id);
    let mut rx = bus.subscribe::<AE>();
    a.publish(decoder_changed(AC::Flac, CF::Flac, R48, None));
    a.publish(decoder_resampler(R48, R48));
    let drain = |rx: &mut EventReceiver<AE>| {
        let env = rx.try_recv().expect("queued event");
        apply_event(&env.event, &env.meta, &q, &state);
    };
    drain(&mut rx);
    drain(&mut rx);
    assert!(check_t0(
        &shared_snapshot(&state, (id, a.id())),
        &(TO::Local, None, AC::Flac, R48)
    ));
    bus.publish(QueueEvent::CurrentTrackChanged { id: Some(other) });
    reopened.publish(decoder_changed(AC::Mp3, CF::MpegAudio, R44, None));
    reopened.publish(decoder_resampler(R44, R48));
    reopened.publish(playback_resampler(R48, R48));
    bus.publish(QueueEvent::CurrentTrackChanged { id: Some(id) });
    drain(&mut rx);
    drain(&mut rx);
    assert_eq!(state.lock().current_track_index, Some(0));
    let snapshot = || shared_snapshot(&state, (id, reopened.id()));
    check_resamplers(&snapshot(), None, None);
    for _ in 0..3 {
        drain(&mut rx);
    }
    assert!(check_t0(&snapshot(), &(TO::Local, None, AC::Mp3, R44)));
    check_resamplers(
        &snapshot(),
        Some(resampler((R44, R48), false)),
        Some(resampler((R48, R48), true)),
    );
    host.close().await;
}

#[kithara::test(native, tokio)]
#[case::up_playback_first(R44, R48, true)]
#[case::up_decoder_first(R44, R48, false)]
#[case::same_playback_first(R48, R48, true)]
#[case::same_decoder_first(R48, R48, false)]
#[case::down_playback_first(R48, R44, true)]
#[case::down_decoder_first(R48, R44, false)]
async fn real_receiver_collapses_native_host_aggregate_with_decoder(
    short_wav: String,
    #[case] native: u32,
    #[case] host_rate: u32,
    #[case] playback_first: bool,
) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let scoped = scope(&bus, id);
    let source = (id, scoped.id());
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::Flac, CF::Flac, native, None));
    drain_apply(&mut rx, 1, &q, &state);
    let converted = native != host_rate;
    if playback_first {
        scoped.publish(playback_resampler(native, host_rate));
        drain_apply(&mut rx, 1, &q, &state);
        check_resamplers(
            &snapshot_at_host(&state, source, host_rate),
            None,
            Some(resampler((native, host_rate), !converted)),
        );
        scoped.publish(decoder_resampler(native, host_rate));
    } else {
        scoped.publish(decoder_resampler(native, host_rate));
        drain_apply(&mut rx, 1, &q, &state);
        check_resamplers(
            &snapshot_at_host(&state, source, host_rate),
            Some(resampler((native, host_rate), !converted)),
            None,
        );
        scoped.publish(playback_resampler(native, host_rate));
    }
    drain_apply(&mut rx, 1, &q, &state);
    let decoder = Some(resampler((native, host_rate), !converted));
    let playback = Some(resampler((host_rate, host_rate), true));
    let snap = snapshot_at_host(&state, source, host_rate);
    assert!(check_t0(&snap, &(TO::Local, None, AC::Flac, native)));
    check_resamplers(&snap, decoder, playback);
    assert_eq!(conversion_count(&snap), usize::from(converted));
    assert_eq!(src_reason_count(&snap), usize::from(converted));
    if converted {
        assert_eq!(
            snap.signal_path
                .as_ref()
                .and_then(|path| path.verdict.clone()),
            Some(SignalPathVerdict::Altered(vec![
                AlterationReason::SampleRateConversion
            ]))
        );
        assert_eq!(snap.signal_path_view.verdict, VerdictKind::Altered);
        assert_eq!(snap.signal_path_view.stages[5].status, StageStatus::Active);
        assert!(snap.signal_path_view.stages[5].detail.contains("kHz ->"));
    } else {
        assert_eq!(
            snap.signal_path
                .as_ref()
                .and_then(|path| path.verdict.clone()),
            Some(SignalPathVerdict::Shared)
        );
        assert_eq!(snap.signal_path_view.verdict, VerdictKind::Shared);
    }
    host.close().await;
}

#[kithara::test(native, tokio)]
#[case::playback_only(false)]
#[case::distinct_decoder(true)]
async fn real_receiver_keeps_aggregate_playback_without_matching_decoder(
    short_wav: String,
    #[case] distinct: bool,
) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let scoped = scope(&bus, id);
    let source = (id, scoped.id());
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::Flac, CF::Flac, R44, None));
    drain_apply(&mut rx, 1, &q, &state);
    if distinct {
        scoped.publish(playback_resampler(R44, R44));
        drain_apply(&mut rx, 1, &q, &state);
        scoped.publish(decoder_resampler(R44, R48));
        drain_apply(&mut rx, 1, &q, &state);
    } else {
        scoped.publish(playback_resampler(R44, R48));
        drain_apply(&mut rx, 1, &q, &state);
    }
    let decoder = distinct.then_some(resampler((R44, R48), false));
    let playback = Some(if distinct {
        resampler((R44, R44), true)
    } else {
        resampler((R44, R48), false)
    });
    let host_rate = if distinct { R44 } else { R48 };
    let snap = snapshot_at_host(&state, source, host_rate);
    assert!(check_t0(&snap, &(TO::Local, None, AC::Flac, R44)));
    check_resamplers(&snap, decoder, playback);
    assert_eq!(conversion_count(&snap), 1);
    assert_eq!(src_reason_count(&snap), 1);
    assert_eq!(
        snap.signal_path
            .as_ref()
            .and_then(|path| path.verdict.clone()),
        Some(SignalPathVerdict::Altered(vec![
            AlterationReason::SampleRateConversion
        ]))
    );
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn real_receiver_route_change_drops_stale_native_host_aggregate(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let state = Mutex::new(UiState::new(&q));
    let bus = EventBus::default();
    let scoped = scope(&bus, id);
    let source = (id, scoped.id());
    let mut rx: EventReceiver<AE> = bus.subscribe();
    scoped.publish(decoder_changed(AC::Flac, CF::Flac, R44, None));
    scoped.publish(playback_resampler(R44, R48));
    scoped.publish(decoder_resampler(R44, R48));
    drain_apply(&mut rx, 3, &q, &state);
    let collapsed = snapshot_at_host(&state, source, R48);
    check_resamplers(
        &collapsed,
        Some(resampler((R44, R48), false)),
        Some(resampler((R48, R48), true)),
    );
    assert_eq!(conversion_count(&collapsed), 1);
    assert_eq!(src_reason_count(&collapsed), 1);
    let observe = |ev, seq| {
        let mut env = publish(&scoped, ev);
        env.meta.seq = seq;
        apply_event(&env.event, &env.meta, &q, &state);
    };
    observe(
        AE::Session(SessionEvent::RouteChanged {
            reason: RouteChangeReason::Unknown,
            previous_route: RouteDescription::default(),
        }),
        120,
    );
    observe(AE::Audio(playback_resampler(R44, R48)), 119);
    observe(AE::Decoder(decoder_resampler(R44, R48)), 118);
    let cleared = snapshot_at_host(&state, source, R48);
    check_resamplers(&cleared, None, None);
    observe(AE::Decoder(decoder_resampler(R44, R48)), 121);
    observe(AE::Audio(playback_resampler(R44, R48)), 122);
    let restored = snapshot_at_host(&state, source, R48);
    check_resamplers(
        &restored,
        Some(resampler((R44, R48), false)),
        Some(resampler((R48, R48), true)),
    );
    assert_eq!(conversion_count(&restored), 1);
    assert_eq!(src_reason_count(&restored), 1);
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn real_receiver_isolates_native_host_aggregate_by_origin(short_wav: String) {
    let (host, q) = queue_off().await;
    let (id, _) = track(&host, 1, &short_wav).await;
    let bus = EventBus::default();
    let accepted = scope(&bus, id);
    let rejected = scope(&bus, id);
    let state = Mutex::new(UiState::new(&q));
    let current = (id, accepted.id());
    let mut rx = bus.subscribe::<AE>();
    accepted.publish(decoder_changed(AC::Flac, CF::Flac, R44, None));
    accepted.publish(playback_resampler(R44, R48));
    accepted.publish(decoder_resampler(R44, R48));
    rejected.publish(decoder_changed(AC::Mp3, CF::MpegAudio, R48, None));
    rejected.publish(decoder_resampler(R48, R48));
    rejected.publish(playback_resampler(R48, R48));
    for _ in 0..6 {
        let env = rx.try_recv().expect("queued media");
        state
            .lock()
            .signal
            .observe_media(&env.event, &env.meta, Some(current));
    }
    let snap = snapshot_at_host(&state, current, R48);
    assert!(check_t0(&snap, &(TO::Local, None, AC::Flac, R44)));
    check_resamplers(
        &snap,
        Some(resampler((R44, R48), false)),
        Some(resampler((R48, R48), true)),
    );
    assert_eq!(conversion_count(&snap), 1);
    assert_eq!(src_reason_count(&snap), 1);
    let late = publish(&rejected, AE::Audio(playback_resampler(R44, R48)));
    state
        .lock()
        .signal
        .observe_media(&late.event, &late.meta, Some(current));
    let isolated = snapshot_at_host(&state, current, R48);
    assert!(check_t0(&isolated, &(TO::Local, None, AC::Flac, R44)));
    check_resamplers(
        &isolated,
        Some(resampler((R44, R48), false)),
        Some(resampler((R48, R48), true)),
    );
    host.close().await;
}
