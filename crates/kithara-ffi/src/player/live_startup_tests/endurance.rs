use std::{
    env,
    fs::{self, File, OpenOptions},
    io::Write,
};

use kithara::{
    decode::DecoderBackend,
    platform::{
        sync::{Arc, mpsc},
        time::{Duration, WallInstant},
        tokio::task::spawn_sync,
    },
    stream::{AudioCodec, ContainerFormat},
};
use kithara_integration_tests::hls_fixture::live::LiveRadio;
use kithara_test_utils::{TestTempDir, pace, wait_until_blocking};

use super::startup::{Completion, Events};
use crate::{
    asset::{FfiAssetLayoutRegistry, FfiAssetStore},
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    meter::FfiOutputMeter,
    native::session::{FfiRealtimeOutput, set_host_output},
    observer::ItemLoadCallback,
    player::AudioPlayer,
    types::{
        FfiItemConfig, FfiItemLoadResult, FfiItemStatus, FfiOutputLevels, FfiPlayerEvent,
        FfiTrackStatus,
    },
};

struct LoadMetadata(mpsc::Sender<FfiItemLoadResult>);

impl ItemLoadCallback for LoadMetadata {
    fn on_complete(&self, result: FfiItemLoadResult) {
        let _ = self.0.send(result);
    }
}

fn seconds() -> u64 {
    let seconds = env::var("KITHARA_RADIO_TEST_SECONDS").map_or(6, |value| {
        value
            .parse()
            .expect("KITHARA_RADIO_TEST_SECONDS must be an integer")
    });
    assert!(
        (6..=1800).contains(&seconds),
        "radio duration must be 6..1800 seconds"
    );
    assert!(
        seconds == 6 || env::var("NEXTEST_PROFILE").as_deref() == Ok("radio-soak"),
        "nondefault radio durations require the manual radio-soak profile"
    );
    seconds
}

fn external_urls() -> Option<[String; 2]> {
    match (
        env::var("KITHARA_RADIO_URL"),
        env::var("KITHARA_RADIO_NEXT_URL"),
    ) {
        (Ok(first), Ok(next)) => {
            assert_eq!(
                env::var("NEXTEST_PROFILE").as_deref(),
                Ok("radio-soak"),
                "external stations require the manual radio-soak profile"
            );
            Some([first, next])
        }
        (Err(env::VarError::NotPresent), Err(env::VarError::NotPresent)) => None,
        _ => panic!("provide both KITHARA_RADIO_URL and KITHARA_RADIO_NEXT_URL"),
    }
}

/// `LiveRadio::encoded` spawns ffmpeg; `WallInstant` checks 1x playback.
/// The gate cases always use six seconds of controlled station playback.
#[kithara::test(platform = apple, tokio, multi_thread, flash(false), timeout(Long))]
#[case::mpeg_ts(ContainerFormat::MpegTs, AudioCodec::AacLc, true)]
#[case::adts(ContainerFormat::Adts, AudioCodec::AacLc, false)]
#[case::fmp4(ContainerFormat::Fmp4, AudioCodec::AacLc, false)]
#[case::mp3(ContainerFormat::MpegAudio, AudioCodec::Mp3, false)]
async fn live_radio_endurance(
    #[case] container: ContainerFormat,
    #[case] codec: AudioCodec,
    #[case] fixed_sequence: bool,
) {
    assert_eq!(seconds(), 6, "long durations require an ignored soak test");
    assert!(
        external_urls().is_none(),
        "external stations require an ignored soak test"
    );
    run_live_radio_endurance(container, codec, fixed_sequence, 6, None).await;
}

// A soak can run for 1800 seconds, beyond every TestBudget tier. The ignored
// native entries use the radio-soak process backstop instead of an in-test cap.
// Select them with --profile radio-soak --run-ignored=only and set
// KITHARA_RADIO_TEST_SECONDS; optional URL pairs select external stations.
macro_rules! radio_soak {
    ($name:ident, $container:ident, $codec:ident, $fixed_sequence:literal) => {
        // Apply the per-poll mode guard before Tokio rewrites the async entry.
        #[kithara::flash(false)]
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "run: just test run --flash=off -p kithara-ffi --lib --features apple --profile radio-soak --run-ignored=only -E 'test(~live_radio_endurance_soak_)'"]
        async fn $name() {
            assert_eq!(
                env::var("NEXTEST_PROFILE").as_deref(),
                Ok("radio-soak"),
                "manual radio endurance requires the radio-soak process backstop"
            );
            kithara::platform::flash::with_ambient(
                false,
                run_live_radio_endurance(
                    ContainerFormat::$container,
                    AudioCodec::$codec,
                    $fixed_sequence,
                    seconds(),
                    external_urls(),
                ),
            )
            .await;
        }
    };
}

radio_soak!(live_radio_endurance_soak_mpeg_ts, MpegTs, AacLc, true);
radio_soak!(live_radio_endurance_soak_adts, Adts, AacLc, false);
radio_soak!(live_radio_endurance_soak_fmp4, Fmp4, AacLc, false);
radio_soak!(live_radio_endurance_soak_mp3, MpegAudio, Mp3, false);

async fn run_live_radio_endurance(
    container: ContainerFormat,
    codec: AudioCodec,
    fixed_sequence: bool,
    seconds: u64,
    external: Option<[String; 2]>,
) {
    assert_eq!(DecoderBackend::default(), DecoderBackend::Apple);
    let declared_live = external.is_some() || container == ContainerFormat::MpegAudio;
    let radio = if external.is_none() {
        Some(LiveRadio::encoded(container, codec, fixed_sequence, seconds).await)
    } else {
        None
    };
    let urls = external.unwrap_or_else(|| {
        let radio = radio.as_ref().expect("controlled radio");
        [
            radio.station_url(false, container).to_string(),
            radio.station_url(true, container).to_string(),
        ]
    });
    spawn_sync(move || {
        set_host_output(FfiRealtimeOutput::Null).expect("autonomous PCM output");
        let cache = TestTempDir::new();
        let mut config = FfiPlayerConfig::for_test();
        config.store = FfiAssetStore::new(
            Some(cache.path().to_str().expect("UTF-8 cache root").to_owned()),
            FfiAssetLayoutRegistry::new(),
        );
        let player = AudioPlayer::new(config).expect("public player");
        let (sender, events) = mpsc::channel();
        player.set_observer(Arc::new(Events(sender)));
        let meter = player.open_output_meter().expect("real output observation");
        let mut run = Run {
            player,
            meter,
            radio,
            urls,
            declared_live,
            started: WallInstant::now(),
            offset: Duration::ZERO,
            evidence: Evidence::new(container, codec),
            events,
        };
        let pause = Duration::from_secs((seconds / 6).min(70));
        let pause_jump = (container != ContainerFormat::MpegAudio)
            .then_some(Duration::from_secs(if seconds > 30 { 70 } else { 20 }));
        let first = Duration::from_secs((seconds - pause.as_secs()) / 3);
        let last = Duration::from_secs(seconds - pause.as_secs()) - first * 2;
        let item = run.start(false);
        run.steady(&item, first, false, "playing");
        run.pause(&item, pause, pause_jump);
        run.player.play();
        run.await_pcm(&item, false);
        run.steady(&item, first, false, "resumed");
        run.player.pause();
        run.player.remove(&item).expect("remove only current item");
        let next = run.start(true);
        run.steady(&next, last, true, "switched");
        run.player.remove_all_items();
        run.meter.release();
        run.report("completed");
    })
    .await
    .expect("client sequence completes");
}

struct Run {
    player: Arc<AudioPlayer>,
    meter: Arc<FfiOutputMeter>,
    radio: Option<LiveRadio>,
    urls: [String; 2],
    declared_live: bool,
    started: WallInstant,
    offset: Duration,
    evidence: Evidence,
    events: mpsc::Receiver<FfiPlayerEvent>,
}

impl Run {
    fn advance(&self) {
        for event in self.events.try_iter() {
            match event {
                FfiPlayerEvent::Error { error } => panic!("player error: {error}"),
                FfiPlayerEvent::TrackStatusChanged {
                    status: FfiTrackStatus::Failed { failure },
                    ..
                } => panic!("track failed: {failure}"),
                _ => {}
            }
        }
        if let Some(radio) = &self.radio {
            radio.advance_elapsed(self.started.elapsed() + self.offset);
        }
    }

    fn start(&mut self, right: bool) -> Arc<AudioPlayerItem> {
        self.advance();
        let item = AudioPlayerItem::new(FfiItemConfig {
            is_live_stream: self.declared_live,
            ..FfiItemConfig::for_test(&self.urls[usize::from(right)])
        });
        let (sender, received) = mpsc::channel();
        self.player
            .load_item(Arc::clone(&item), Arc::new(LoadMetadata(sender)));
        let mut metadata = None;
        wait_until_blocking(Duration::from_secs(3), "live source metadata", || {
            self.advance();
            metadata = received.try_recv().ok();
            metadata.is_some()
        })
        .expect("canonical source metadata resolves before insertion");
        assert!(metadata.expect("load result").is_playable);
        assert!(item.is_live_stream());
        assert!(
            item.is_playable(0.0, Vec::new()),
            "live readiness cannot depend on finite buffered ranges"
        );
        self.player
            .insert(item.clone(), None)
            .expect("insert prepared item");
        wait_until_blocking(Duration::from_secs(3), "queue readiness", || {
            self.advance();
            item.state().status == FfiItemStatus::ReadyToPlay
        })
        .unwrap_or_else(|error| {
            panic!("{error}; {:?}; {:?}", self.player.snapshot(), item.state())
        });
        let (sender, completed) = mpsc::channel();
        self.player.seek(0.0, None, Arc::new(Completion(sender)));
        self.player.play();
        self.await_pcm(&item, right);
        assert_eq!(
            completed.try_recv(),
            Ok(true),
            "initial unchanged seek settles"
        );
        item
    }

    fn useful(&self, levels: FfiOutputLevels, right: bool) -> bool {
        if self.radio.is_some() {
            let (signal, silence) = if right {
                (levels.right, levels.left)
            } else {
                (levels.left, levels.right)
            };
            signal > 0.01 && silence < signal * 0.1
        } else {
            levels.left.max(levels.right) > 0.0001
        }
    }

    fn await_pcm(&mut self, item: &Arc<AudioPlayerItem>, right: bool) {
        wait_until_blocking(
            Duration::from_secs(3),
            "fresh nonzero PCM for the requested item",
            || {
                self.advance();
                assert_ne!(
                    item.state().status,
                    FfiItemStatus::Failed,
                    "{:?}",
                    item.state()
                );
                self.player
                    .current_item()
                    .is_some_and(|current| Arc::ptr_eq(&current, item))
                    && self.player.rate() == 1.0
                    && self.player.current_time() > 0.1
                    && self
                        .meter
                        .latest()
                        .is_some_and(|levels| self.useful(levels, right))
            },
        )
        .unwrap_or_else(|error| {
            panic!(
                "{error}; {:?}; {:?}; PCM={:?}",
                self.player.snapshot(),
                item.state(),
                self.meter.latest()
            )
        });
    }

    fn steady(
        &mut self,
        item: &Arc<AudioPlayerItem>,
        duration: Duration,
        right: bool,
        phase: &'static str,
    ) {
        self.report(phase);
        let end = WallInstant::now() + duration;
        let mut checked = WallInstant::now();
        let mut position = self.player.current_time();
        let phase_start = checked;
        let phase_position = position;
        let phase_windows = self.evidence.windows;
        let phase_useful = self.evidence.useful;
        let mut fresh = 0;
        let mut audible = 0;
        let mut last_audible = WallInstant::now();
        while WallInstant::now() < end {
            self.advance();
            assert_eq!(
                self.player.rate(),
                1.0,
                "{phase}: {:?}; {:?}",
                self.player.snapshot(),
                item.state()
            );
            assert!(item.is_playable(self.player.current_time(), item.state().loaded_ranges));
            if let Some(levels) = self.meter.poll() {
                fresh += 1;
                let useful = self.useful(levels, right);
                audible += usize::from(useful);
                if useful {
                    last_audible = WallInstant::now();
                }
                self.evidence.observe(levels, useful);
            }
            assert!(
                last_audible.elapsed() < Duration::from_secs(10),
                "{phase}: no useful PCM for ten seconds"
            );
            if checked.elapsed() >= Duration::from_secs(1) {
                let next = self.player.current_time();
                assert!(
                    next > position + checked.elapsed().as_secs_f64() * 0.8,
                    "{phase}: clock stalled at {position}; {:?}",
                    self.player.snapshot()
                );
                assert!(fresh > 0, "{phase}: output stopped publishing PCM windows");
                if self.radio.is_some() {
                    assert!(audible > 0, "{phase}: missing expected channel PCM");
                }
                checked = WallInstant::now();
                position = next;
                fresh = 0;
                audible = 0;
            }
            self.evidence.heartbeat(
                self.started.elapsed(),
                phase,
                self.player.rate(),
                self.player.current_time(),
            );
            pace(Duration::from_millis(20));
        }
        assert!(
            self.player.current_time() > phase_position + phase_start.elapsed().as_secs_f64() * 0.8,
            "{phase}: media clock did not advance through the phase"
        );
        assert!(
            self.evidence.windows > phase_windows,
            "{phase}: no fresh PCM windows"
        );
        if self.radio.is_some() {
            assert!(
                self.evidence.useful > phase_useful,
                "{phase}: no requested channel PCM"
            );
        }
        self.report(phase);
    }

    fn pause(&mut self, item: &Arc<AudioPlayerItem>, duration: Duration, jump: Option<Duration>) {
        self.player.pause();
        wait_until_blocking(Duration::from_secs(1), "applied pause", || {
            self.player.rate() == 0.0
        })
        .expect("pause applies");
        let position = self.player.current_time();
        if self.radio.is_some()
            && let Some(jump) = jump
        {
            self.offset += jump - duration;
        }
        let end = WallInstant::now() + duration;
        let paused_at = WallInstant::now();
        self.evidence.levels = None;
        self.report("paused");
        while WallInstant::now() < end {
            self.advance();
            assert_eq!(
                self.player.rate(),
                0.0,
                "live refresh resumed a paused item"
            );
            assert!(
                (self.player.current_time() - position).abs() < 0.05,
                "paused clock advanced"
            );
            assert!(
                self.player
                    .current_item()
                    .is_some_and(|current| Arc::ptr_eq(&current, item))
            );
            if let Some(levels) = self.meter.poll() {
                let audible = levels.left.max(levels.right) > 0.0001;
                if paused_at.elapsed() >= Duration::from_millis(100) {
                    assert!(!audible, "paused output still contains nonzero PCM");
                }
                self.evidence.observe(levels, audible);
            }
            self.evidence.heartbeat(
                self.started.elapsed(),
                "paused",
                0.0,
                self.player.current_time(),
            );
            pace(Duration::from_millis(20));
        }
    }

    fn report(&mut self, phase: &str) {
        self.evidence.write(
            self.started.elapsed(),
            phase,
            self.player.rate(),
            self.player.current_time(),
        );
    }
}

struct Evidence {
    file: Option<File>,
    next: Duration,
    levels: Option<FfiOutputLevels>,
    windows: u64,
    useful: u64,
}

impl Evidence {
    fn new(container: ContainerFormat, codec: AudioCodec) -> Self {
        let file = env::var_os("KITHARA_RADIO_EVIDENCE_DIR").map(|path| {
            fs::create_dir_all(&path).expect("create radio evidence directory");
            let path = std::path::PathBuf::from(path).join(format!(
                "{container:?}-{codec:?}-{}.tsv",
                std::process::id()
            ));
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(path)
                .expect("create unique radio evidence");
            writeln!(file, "elapsed\tphase\trate\tposition\tfresh_windows\tuseful_windows\tlast_left\tlast_right").expect("evidence header");
            file
        });
        Self {
            file,
            next: Duration::ZERO,
            levels: None,
            windows: 0,
            useful: 0,
        }
    }

    fn observe(&mut self, levels: FfiOutputLevels, useful: bool) {
        assert!(
            levels.left.is_finite() && levels.right.is_finite(),
            "PCM peaks must be finite"
        );
        self.windows += 1;
        self.useful += u64::from(useful);
        self.levels = Some(levels);
    }

    fn heartbeat(&mut self, elapsed: Duration, phase: &str, rate: f32, position: f64) {
        if elapsed >= self.next {
            self.write(elapsed, phase, rate, position);
            self.next = elapsed + Duration::from_secs(30);
        }
    }

    fn write(&mut self, elapsed: Duration, phase: &str, rate: f32, position: f64) {
        if let Some(file) = &mut self.file {
            let (left, right) = self
                .levels
                .map_or((0.0, 0.0), |value| (value.left, value.right));
            writeln!(
                file,
                "{:.3}\t{phase}\t{rate}\t{position:.3}\t{}\t{}\t{left:.6}\t{right:.6}",
                elapsed.as_secs_f64(),
                self.windows,
                self.useful
            )
            .expect("write radio evidence");
            file.flush().expect("publish radio evidence");
        }
    }
}
