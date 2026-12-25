use std::num::NonZeroU32;

use ::kithara::{
    abr::{AbrMode, VariantDuration, VariantIndex, VariantInfo},
    audio::{
        AudioEvent, DecoderBackend, DecoderChangeCause, DecoderEvent, PlaybackResamplerKind,
        ResamplerKind,
    },
    effects::GainDb,
    events::TrackId,
    host::DeckId,
    platform::sync::Mutex,
    play::{
        AlterationReason, OutputMode, Pitch, RouteChangeReason, RouteDescription, SessionEvent,
        SignalPathSnapshot, SignalPathStage, SignalPathVerdict, TrackSettings, TransportOrigin,
        WarpControls,
    },
    signal::{AudioSpec, ChannelLayout},
    stream::{AudioCodec, ContainerFormat},
};
use kithara_test_utils::kithara;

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

mod consts {
    pub(super) const BIT_DEPTH_16: u16 = 16;
    pub(super) const BOOST_DB: f32 = 4.0;
    pub(super) const FLAC_BPS: u64 = 900_000;
    pub(super) const RATE_44K: u32 = 44_100;
    pub(super) const RATE_48K: u32 = 48_000;
    pub(super) const RESAMPLING_STAGE: usize = 5;
    pub(super) const STEREO_CH: u16 = 2;
    pub(super) const TRACK_ONE: u64 = 1;
    pub(super) const TRACK_TWO: u64 = 2;
}

struct Rig {
    queue: AppQueueControl,
    state: Mutex<UiState>,
}

impl Rig {
    fn new(queue: AppQueueControl) -> Self {
        Self {
            state: Mutex::new(UiState::new(&queue)),
            queue,
        }
    }

    fn edit(&self, f: impl FnOnce(&mut UiState)) {
        f(&mut self.state.lock());
    }

    fn apply(&self, id: TrackId, event: AnalysisEvent) {
        apply_event(&event, Some(id), &self.queue, &self.state);
    }

    fn decode(&self, id: TrackId, m: (AudioCodec, ContainerFormat), r: (u32, Option<u32>)) {
        let ev = DecoderEvent::DecoderChanged {
            backend: DecoderBackend::Symphonia,
            codec: Some(m.0),
            container: Some(m.1),
            sample_rate: r.0,
            channels: consts::STEREO_CH,
            bit_depth: Some(consts::BIT_DEPTH_16),
            bitrate: None,
            cause: DecoderChangeCause::Initial,
            variant: r.1,
            base_offset: 0,
            duration: None,
            gapless: None,
        };
        self.apply(id, AnalysisEvent::Decoder(ev));
    }

    fn resample(&self, id: TrackId, rates: (u32, u32), active: bool) {
        use PlaybackResamplerKind as PK;
        use ResamplerKind as RK;
        let (backend, play) = if active {
            (RK::Rubato, PK::Rubato)
        } else {
            (RK::None, PK::None)
        };
        let (input_rate, output_rate) = rates;
        let channels = consts::STEREO_CH;
        let d_ev = DecoderEvent::ResamplerConfigured {
            backend,
            input_rate,
            output_rate,
            channels,
            bypassed: !active,
        };
        let p_ev = AudioEvent::PlaybackResamplerConfigured {
            backend: play,
            host_sample_rate: output_rate,
            source_sample_rate: input_rate,
            active,
        };
        self.apply(id, AnalysisEvent::Decoder(d_ev));
        self.apply(id, AnalysisEvent::Audio(p_ev));
    }

    fn snap(&self, eq: Vec<GainDb>, cfg: TrackSettings, out: SignalOutputContext) -> DeckSnapshot {
        snap_state(&self.state.lock(), eq, cfg, out)
    }

    fn shared(&self) -> DeckSnapshot {
        let out = host_48k(OutputMode::SharedMixer);
        self.snap(Vec::<GainDb>::new(), TrackSettings::default(), out)
    }
}

fn snap_state(
    state: &UiState,
    eq: Vec<GainDb>,
    cfg: TrackSettings,
    out: SignalOutputContext,
) -> DeckSnapshot {
    DeckSnapshot::builder()
        .id(DeckId::allocate().expect("fixture deck id"))
        .letter("a")
        .strip(MixStrip::new(0, 1))
        .eq_bands(eq)
        .tempo(TempoPercent::DEFAULT)
        .synced(false)
        .settings(cfg)
        .warp_controls_available(true)
        .signal_output(out)
        .state(state)
        .build()
}

fn host_48k(mode: OutputMode) -> SignalOutputContext {
    SignalOutputContext {
        channels: Some(consts::STEREO_CH),
        mode: Some(mode),
        sample_rate_hz: Some(consts::RATE_48K),
        ..SignalOutputContext::default()
    }
}

#[kithara::test(native, tokio)]
async fn live_resampling_format_and_route_changes_settle_cleanly() {
    use consts::{RATE_44K, RATE_48K, RESAMPLING_STAGE, TRACK_ONE};
    let idle = snap_state(
        &UiState::empty(),
        Vec::<GainDb>::new(),
        TrackSettings::default(),
        SignalOutputContext::default(),
    );
    assert!(idle.signal_path.is_none() && idle.signal_path_view.stages.is_empty());
    let empty: Option<&SignalPathSnapshot> = None;
    assert_eq!(SignalPathView::from(empty), SignalPathView::default());
    let (host, queue) = queue_off().await;
    let (id, _) = track(&host, TRACK_ONE, "file:///tmp/tone.wav").await;
    let rig = Rig::new(queue);
    rig.decode(
        id,
        (AudioCodec::Pcm, ContainerFormat::Wav),
        (RATE_44K, None),
    );
    rig.resample(id, (RATE_44K, RATE_48K), true);
    let active = rig.shared();
    let stage = &active.signal_path_view.stages[RESAMPLING_STAGE];
    assert!(stage.status == "ACTIVE" && stage.detail.contains("44.1 kHz -> 48.0 kHz"));
    let spec = |r| AudioSpec::new(ChannelLayout::STEREO, NonZeroU32::new(r).expect("rate"));
    let fmt = AudioEvent::FormatChanged {
        old: spec(RATE_44K),
        new: spec(RATE_48K),
    };
    rig.apply(id, AnalysisEvent::Audio(fmt));
    rig.resample(id, (RATE_48K, RATE_48K), false);
    assert_eq!(rig.shared().signal_path_view.verdict, "SHARED");
    let route = SessionEvent::RouteChanged {
        reason: RouteChangeReason::Unknown,
        previous_route: RouteDescription::default(),
    };
    rig.apply(id, AnalysisEvent::Session(route));
    let st = rig.state.lock().clone();
    let facts = st.signal.facts_for(Some(id));
    assert!(facts.decoder_resampler.is_none() && facts.playback_resampler.is_none());
    assert_eq!(facts.media.codec, Some(AudioCodec::Pcm));
    let out = host_48k(OutputMode::ExclusiveDirect);
    let excl = rig.snap(Vec::<GainDb>::new(), TrackSettings::default(), out);
    assert!(excl.signal_path_view.unverified && excl.signal_path_view.verdict == "UNVERIFIED");
    host.close().await;
}

#[kithara::test(native, tokio)]
async fn eq_keylock_speed_abr_and_preload_isolation_hold() {
    use consts::{BOOST_DB, FLAC_BPS, RATE_44K, RATE_48K, TRACK_ONE, TRACK_TWO};
    let (host, queue) = queue_off().await;
    let (id, _) = track(&host, TRACK_ONE, "https://example.test/live.m3u8").await;
    let rig = Rig::new(queue);
    rig.edit(|st| {
        st.abr_variants = vec![AbrVariant {
            index: 0,
            label: String::new(),
            detail: String::new(),
        }];
        st.abr_mode = Some(AbrMode::Auto(None));
    });
    rig.decode(
        id,
        (AudioCodec::AacLc, ContainerFormat::Fmp4),
        (RATE_48K, Some(0)),
    );
    assert!(matches!(
        &rig.shared().signal_path.as_ref().expect("path").stages[0],
        SignalPathStage::TransportAndCodec {
            origin: TransportOrigin::Hls { adaptive: true },
            codec: Some(AudioCodec::AacLc),
            ..
        }
    ));
    rig.edit(|st| {
        st.abr_mode = Some(AbrMode::manual(1));
        st.active_variant = Some(VariantInfo {
            bandwidth_bps: Some(FLAC_BPS),
            codecs: Some("flac".into()),
            container: Some("audio/flac".into()),
            name: None,
            duration: VariantDuration::Unknown,
            variant_index: VariantIndex::new(1),
        });
    });
    rig.decode(
        id,
        (AudioCodec::Flac, ContainerFormat::Flac),
        (RATE_48K, Some(1)),
    );
    assert_eq!(rig.shared().signal_path_view.verdict, "SHARED");
    let g = GainDb::default();
    let boost = vec![g, g, g, GainDb::from(BOOST_DB)];
    let out = host_48k(OutputMode::SharedMixer);
    let def = TrackSettings::default();
    assert_eq!(
        rig.snap(boost.clone(), def, out.clone())
            .signal_path_view
            .verdict,
        "SHARED"
    );
    let mut four = out.clone();
    four.eq_mode = EqMode::FourBand;
    assert!(matches!(
        rig.snap(boost, def, four).signal_path.and_then(|p| p.verdict),
        Some(SignalPathVerdict::Altered(r)) if r == vec![AlterationReason::EqOrEffects]
    ));
    let held = TrackSettings::builder()
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .build();
    assert_eq!(
        rig.snap(Vec::<GainDb>::new(), held, out)
            .signal_path_view
            .verdict,
        "ALTERED"
    );
    let (next_id, _) = track(&host, TRACK_TWO, "file:///tmp/next.mp3").await;
    rig.decode(
        next_id,
        (AudioCodec::Mp3, ContainerFormat::MpegAudio),
        (RATE_44K, None),
    );
    assert_eq!(
        rig.state.lock().signal.facts_for(Some(id)).media.codec,
        Some(AudioCodec::Flac)
    );
    host.close().await;
}
