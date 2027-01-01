use std::rc::Rc;

use kithara::ui::{
    app::App,
    module::IconName,
    registry::ValueKind,
    render::{
        PortalMapView, PortalTarget, ReadValue, Reads, ScalarRange, Scope, Skin, StereoLevels,
        TableCell, TableRow, TreeRow, UiEvent, WaveBands, WaveBucket, WaveformView,
    },
    skin::ColorRole,
};
use kithara_app_library::Registration;

use super::page::Page;
use crate::gui::{
    library::{Library, StartupSource},
    test_fixture,
    ui::{cache::DeckLayout, endpoints::readable_kind, package::Package},
};

fn startup() -> Vec<Registration> {
    vec![StartupSource::registered(vec![
        "/music/Midnight Signal.flac".to_owned(),
        "https://example.test/Parallel Lines.m3u8".to_owned(),
    ])]
}

pub(super) fn package() -> Result<Rc<Package>, String> {
    test_fixture::mount(None, startup())
        .map(|(package, _)| package)
        .map_err(|error| format!("package: {error}"))
}

pub(super) struct Fixture {
    page: Page,
    package: Rc<Package>,
    library: Library,
    rows: Vec<TableRow<'static>>,
}

impl Fixture {
    const BPM: f32 = 124.0;
    const LEVELS: StereoLevels = StereoLevels {
        l: 0.58,
        r: 0.46,
        volume: 0.72,
    };
    const SCALAR: f64 = 0.5;

    pub(super) fn new(page: Page, package: Rc<Package>) -> Result<Self, String> {
        let library =
            Library::new(startup(), package.text()).map_err(|error| format!("library: {error}"))?;
        Ok(Self {
            page,
            package,
            library,
            rows: vec![
                TableRow::new(vec![TableCell::text("title", "Midnight Signal")], false),
                TableRow::new(vec![TableCell::text("title", "Parallel Lines")], false),
            ],
        })
    }

    fn on(endpoint: &str) -> bool {
        matches!(
            endpoint,
            "deck.key.transpose_hidden"
                | "deck.eq.three_band"
                | "deck.stream.quality_ready"
                | "deck.stream.error_hidden"
                | "recording.idle"
                | "master.limiter.enabled"
        )
    }
}

impl Reads for Fixture {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        /// The startup branch, selected, so both hosts draw a row.
        const TREE: [TreeRow<'static>; 1] = [TreeRow {
            label: "Startup",
            count: Some(2),
            expanded: None,
            page: false,
            icon: IconName::Playlist,
            muted: false,
            selected: true,
            depth: 0,
        }];
        /// Two decks on the tempo axis. An empty target list would draw an
        /// axis with nothing on it and still pass the page's budget.
        const TEMPOS: [PortalTarget; 2] = [
            PortalTarget {
                bpm: Fixture::BPM,
                is_selected: true,
            },
            PortalTarget {
                bpm: 128.0,
                is_selected: false,
            },
        ];
        const WAVE: [WaveBucket; 8] = [
            WaveBucket {
                left: [0, 13, 13, 77],
                right: [0, 13, 13, 77],
            },
            WaveBucket {
                left: [0, 26, 26, 153],
                right: [0, 26, 26, 153],
            },
            WaveBucket {
                left: [0, 0, 0, 102],
                right: [0, 0, 0, 102],
            },
            WaveBucket {
                left: [0, 20, 20, 204],
                right: [0, 20, 20, 204],
            },
            WaveBucket {
                left: [0, 0, 0, 128],
                right: [0, 0, 0, 128],
            },
            WaveBucket {
                left: [0, 8, 8, 179],
                right: [0, 8, 8, 179],
            },
            WaveBucket {
                left: [0, 0, 0, 89],
                right: [0, 0, 0, 89],
            },
            WaveBucket {
                left: [0, 13, 13, 140],
                right: [0, 13, 13, 140],
            },
        ];

        if endpoint == "ui.layout.selected@layout=1" {
            return Some(ReadValue::Bool(self.page.layout == DeckLayout::Single));
        }
        match endpoint {
            "ui.module.hidden@module=ov" => return Some(ReadValue::Bool(true)),
            "ui.band.front" => return Some(ReadValue::Text(self.page.front)),
            "ui.band.selected@module=ov" => return Some(ReadValue::Bool(self.page.front == "ov")),
            "ui.band.selected@module=master" => {
                return Some(ReadValue::Bool(self.page.front == "master"));
            }
            _ => {}
        }

        let (base, scope) = Scope::split(endpoint);
        let deck = scope.get("deck");
        let unit = scope.get("slot");
        match base {
            "rack.slot" => return Some(ReadValue::Scalar(0.0)),
            "rack.selected" => return Some(ReadValue::Bool(unit == Some("0"))),
            "rack.caption" => {
                return Some(ReadValue::Text(match scope.get("param")? {
                    "0" => "2.5s",
                    "1" => "40%",
                    _ => "80%",
                }));
            }
            "deck.eq.bands" => return Some(ReadValue::Scalar(3.0)),
            "mixer.active" => return Some(ReadValue::Bool(deck == Some("a"))),
            "mixer.filter" => {
                return Some(ReadValue::Scalar(if deck == Some("a") {
                    -0.45
                } else {
                    0.0
                }));
            }
            "mixer.route" => {
                return Some(ReadValue::Scalar(match (deck, unit) {
                    (Some("a"), Some("0")) => -0.55,
                    (Some("a"), Some("2")) => 0.37,
                    (Some("b"), Some("1")) => 0.07,
                    _ => 0.0,
                }));
            }
            _ => {}
        }
        if base == "library.page" {
            return self.library.page().map(ReadValue::Text);
        }
        if let Some(value) = slot(base, scope) {
            return Some(value);
        }
        let value = match readable_kind(base)? {
            ValueKind::Color => ReadValue::Color(ColorRole::Key4m),
            ValueKind::Bool => ReadValue::Bool(Self::on(base)),
            ValueKind::Scalar if base == "master.limiter.ceiling" => ReadValue::Scalar(0.975),
            ValueKind::Scalar => ReadValue::Scalar(Self::SCALAR),
            ValueKind::Stereo if base == "recording.levels" => {
                ReadValue::Stereo(StereoLevels::default())
            }
            ValueKind::Stereo => ReadValue::Stereo(Self::LEVELS),
            ValueKind::Text => ReadValue::Text(text(base)),
            ValueKind::Waveform => ReadValue::Waveform(WaveformView {
                bands: WaveBands::Three,
                buckets: &WAVE,
                revision: 0,
                beats: &[],
                cues: &[],
                downbeats: &[],
                unready: &[],
                bpm: Some(Self::BPM),
                r#loop: None,
            }),
            ValueKind::PortalMap => ReadValue::PortalMap(PortalMapView {
                master: Self::BPM,
                min: 60.0,
                max: 200.0,
                targets: &TEMPOS,
            }),
            ValueKind::Range => ReadValue::Range(ScalarRange {
                min: 0.25,
                max: 0.8,
            }),
            ValueKind::Table => ReadValue::Table(&self.rows),
            ValueKind::Tree => ReadValue::Tree(&TREE),
            _ => return None,
        };
        Some(value)
    }
}

fn slot(endpoint: &str, scope: Scope<'_>) -> Option<ReadValue<'static>> {
    let (choice, name, on, travel) = match scope.get("slot")? {
        "1" => ("sub", "SUB", true, 0.4),
        "2" => ("eq", "EQ", false, 0.5),
        "3" => ("glue", "GLUE", true, 0.35),
        _ => ("empty", "\u{2014}", false, 0.5),
    };
    let named = scope.get("choice") == Some(choice);
    Some(match endpoint {
        "master.slot.name" => ReadValue::Text(name),
        "master.slot.on" => ReadValue::Bool(on),
        "master.slot.selected" => ReadValue::Bool(named),
        "master.slot.absent" => ReadValue::Bool(!named),
        "master.slot.control" => ReadValue::Scalar(travel),
        _ => return None,
    })
}

fn text(endpoint: &str) -> &'static str {
    match endpoint {
        "deck.playback.bpm" => "124.0",
        "deck.track.key" => "4m",
        "deck.key.sounding" => "4m",
        "deck.key.transpose" => "",
        "source.status" => "",
        "deck.playback.remain" => "-03:42",
        "deck.playback.tempo" => "+0.0%",
        "deck.stream.quality" => "320 kbps",
        "deck.signal_path.verdict" => "SHARED",
        "deck.signal_path.summary" => "Transparent path via shared OS mixer",
        "broadcast.url" => "OFF AIR",
        "broadcast.segments"
        | "broadcast.dropped_samples"
        | "broadcast.active_listeners"
        | "recording.bytes" => "0",
        "broadcast.last_error"
        | "broadcast.qr"
        | "recording.last_error"
        | "recording.bar_timer" => "",
        "recording.elapsed" => "00:00:00",
        "recording.timer" => "—",
        "recording.action" => "REC",
        "recording.title" => "Record the master",
        "recording.size" => "— MB",
        "recording.gain_caption" => "0 dB",
        "clock.bpm" => "124.00",
        "master.limiter.caption" => "\u{2212}0.3 dB",
        "master.limiter.caption_title" => "Ceiling",
        "master.limiter.ceiling_title" => "Ceiling \u{2212}0.3 dB",
        "master.limiter.protection" => "ON",
        "master.limiter.protection_title" => "The output is protected",
        _ => "Fixture",
    }
}

impl App for Fixture {
    fn document(&self) -> &str {
        self.package.document(self.page.layout)
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.package.skin()
    }

    fn update(&mut self, _event: UiEvent) {}
}
