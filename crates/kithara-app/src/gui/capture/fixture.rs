use std::rc::Rc;

use kithara::ui::{
    app::App,
    module::IconName,
    registry::ValueKind,
    render::{
        PortalMapView, PortalTarget, ReadValue, Reads, ScalarRange, Scope, Skin, StereoLevels,
        TableCell, TableRow, TreeRow, UiEvent, WaveBands, WaveBucket, WaveformView,
    },
};
use kithara_app_library::Registration;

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
    layout: DeckLayout,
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

    pub(super) fn new(layout: DeckLayout, package: Rc<Package>) -> Result<Self, String> {
        let library =
            Library::new(startup(), package.text()).map_err(|error| format!("library: {error}"))?;
        Ok(Self {
            layout,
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
            return Some(ReadValue::Bool(self.layout == DeckLayout::Single));
        }
        if matches!(
            endpoint,
            "ui.module.hidden@module=ov" | "ui.band.selected@module=ov"
        ) {
            return Some(ReadValue::Bool(true));
        }

        let (base, _) = Scope::split(endpoint);
        if base == "library.page" {
            return self.library.page().map(ReadValue::Text);
        }
        let value = match readable_kind(base)? {
            ValueKind::Color => ReadValue::Color(kithara::ui::skin::ColorRole::Key4m),
            ValueKind::Bool => ReadValue::Bool(Self::on(base)),
            ValueKind::Scalar => ReadValue::Scalar(Self::SCALAR),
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
        "broadcast.segments" | "broadcast.dropped_samples" | "broadcast.active_listeners" => "0",
        "broadcast.last_error" | "broadcast.qr" | "recording.last_error" => "",
        "recording.elapsed" => "00:00:00",
        "recording.bytes" => "0",
        "clock.bpm" => "124.00",
        "ui.band.front" => "ov",
        "master.limiter.caption" => "\u{2212}6.0 dB",
        "master.limiter.caption_title" => "Ceiling",
        "master.limiter.ceiling_title" => "Ceiling \u{2212}6.0 dB",
        "master.limiter.protection" => "ON",
        "master.limiter.protection_title" => "The output is protected",
        _ => "Fixture",
    }
}

impl App for Fixture {
    fn document(&self) -> &str {
        self.package.document(self.layout)
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        self.package.skin()
    }

    fn update(&mut self, _event: UiEvent) {}
}
