use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use kithara_ui::{
    builtin,
    ids::SourceUri,
    interact::ScrollAxis,
    render::{
        ReadValue, Reads, Scope, ScrollSnap, Skin, SnapMode, StereoLevels, TreeRow, WaveBands,
        WaveBucket, WaveformView, WriteValue,
    },
    skin::ScrollStyle,
};
use num_traits::cast::AsPrimitive;

use super::{
    consts,
    data::CATALOG,
    pages::{
        clock::ClockState,
        menu::{ContextState, MenuState},
        mixer::MixerState,
        pivot::PivotState,
        routing::RoutingState,
        scene::SceneState,
        stress::StressState,
        transport::DeckTransport,
    },
    quality::QualityState,
    static_reads,
};
use crate::sections::{self, Page};

/// The face families the assets page sets its specimen in, named as the
/// document writes them. Page switches and endpoints build from this list.
/// Add families here and in the document.
pub const FONT_FAMILIES: [&str; 3] = ["display", "sans", "mono"];

/// What this application moves on the page it is showing.
///
/// A document declares its own motion and a host reads that declaration off
/// the compiled page. This is the other kind, which no document can declare: a
/// reading the application hands over afresh every frame. The window needs
/// this before ticking, and the tick needs what to move. Both read one
/// answer instead of separate page lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Feed {
    Bench,
    Vis,
    Phase,
    Clock,
}

impl Feed {
    fn of(tab: Page) -> Option<Self> {
        match tab {
            "stress" => Some(Self::Bench),
            "vis" => Some(Self::Vis),
            "objects" => Some(Self::Phase),
            "motion" | "sprites" | "lottie" | "scene" => Some(Self::Clock),
            _ => None,
        }
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct DemoReads {
    collapsed: BTreeSet<String>,
    clock: ClockState,
    context: ContextState,
    transport: DeckTransport,
    menu: MenuState,
    mixer: MixerState,
    /// The page on screen, owned by screen state and updated after each turn.
    /// Fed pages update only while shown.
    showing: Page,
    pivot: PivotState,
    quality: QualityState,
    routing: RoutingState,
    scene: SceneState,
    snap: ScrollSnap,
    stress: StressState,
    library_query: String,
    /// The one tab of the rail that is open.
    rail: String,
    /// The processor in the FX slot.
    fx: String,
    tree_expanded: Vec<bool>,
    tree_rows: Vec<TreeRow<'static>>,
    tree_visible_indices: Vec<usize>,
    wave_beats: Vec<f32>,
    wave_downbeats: Vec<f32>,
    waveform: Vec<WaveBucket>,
    table_columns: [bool; 9],
    table_widths: BTreeMap<String, f64>,
    vis_levels: [f32; 2],
    knobs: [f64; consts::KNOBS.len()],
    button_cue: bool,
    button_play: bool,
    button_sync: bool,
    checkbox_off: bool,
    checkbox_on: bool,
    chip_active: bool,
    chip_inactive: bool,
    deck_tag_master: bool,
    deck_tag_active: bool,
    toggle_off: bool,
    toggle_on: bool,
    lottie_scrub: f32,
    motion_clock: f32,
    motion_phase: f32,
    sprite_scrub: f32,
    settings: SettingsDemo,
    vis_phase: f32,
    levels_volume: f64,
    segmented_index: f64,
    vis_time_secs: f64,
    volume: f64,
    vis_rng: u32,
    /// Which family the assets page sets its specimen in, as an index into
    /// [`FONT_FAMILIES`]. It sits beside the skin for the same reason: the
    /// choice outlives the page it was made on.
    active_font: usize,
    /// Which shipped skin the gallery wears, as an index into
    /// [`skins`]. It lives beside the page rather than on it, so a
    /// skin chosen here outlives every page turned afterwards.
    #[field(get, vis = "pub(crate)", copy)]
    active_skin: usize,
    library_scope: usize,
    table_preset: usize,
    tree_selected: usize,
    vis_preset: usize,
}

impl Default for DemoReads {
    fn default() -> Self {
        let (wave_beats, wave_downbeats) = beat_grid();
        let tree_expanded = CATALOG
            .tree
            .iter()
            .map(|row| row.expanded.unwrap_or(false))
            .collect();
        let tree_selected = CATALOG
            .tree
            .iter()
            .position(|row| row.selected)
            .unwrap_or_default();
        let mut reads = Self {
            wave_beats,
            wave_downbeats,
            tree_expanded,
            tree_selected,
            showing: sections::first(),
            active_skin: 0,
            active_font: 0,
            button_cue: false,
            button_play: false,
            button_sync: true,
            checkbox_off: false,
            checkbox_on: true,
            chip_active: true,
            chip_inactive: false,
            deck_tag_master: true,
            deck_tag_active: false,
            collapsed: BTreeSet::new(),
            clock: ClockState::default(),
            context: ContextState::default(),
            knobs: [0.35, 0.5, 0.65, 0.8, 0.6, 0.4, 0.5, 0.5, 0.5],
            levels_volume: 0.7,
            library_query: String::new(),
            rail: consts::RAIL_OPEN.to_owned(),
            fx: "sub".to_owned(),
            library_scope: 0,
            menu: MenuState::default(),
            pivot: PivotState::default(),
            mixer: MixerState::default(),
            quality: QualityState::default(),
            routing: RoutingState::default(),
            scene: SceneState::default(),
            snap: ScrollSnap::builder()
                .axis(ScrollAxis::Vertical)
                .snap(SnapMode::Item {
                    extent: 40.0,
                    band: 0.5,
                })
                .keys(vec![0, 1, 2, 3, 4, 5])
                .build(),
            segmented_index: 2.0,
            stress: StressState::default(),
            toggle_off: false,
            toggle_on: true,
            volume: 0.7,
            waveform: waveform(),
            transport: DeckTransport::new(
                consts::BPM_VALUE,
                consts::CUES,
                consts::DURATION_SECS,
                consts::LOOP_REGION,
                consts::POSITION_SECS,
                consts::ZOOM,
            ),
            table_columns: consts::TABLE_QUEUE,
            table_widths: BTreeMap::new(),
            table_preset: consts::TABLE_QUEUE_PRESET,
            tree_rows: Vec::with_capacity(CATALOG.tree.len()),
            tree_visible_indices: Vec::with_capacity(CATALOG.tree.len()),
            motion_phase: consts::MOTION_START,
            motion_clock: consts::MOTION_CLOCK_START,
            sprite_scrub: consts::SPRITE_SCRUB_START,
            settings: SettingsDemo::default(),
            lottie_scrub: consts::LOTTIE_SCRUB_START,
            vis_levels: [0.66, 0.52],
            vis_phase: 0.0,
            vis_preset: 0,
            vis_time_secs: 0.0,
            vis_rng: 0x8a17_4c3d,
        };
        reads.rebuild_tree();
        reads
    }
}

impl DemoReads {
    fn demo_write(&mut self, id: &str, value: WriteValue) {
        let presets = CATALOG.vis_presets.len();
        match (id, value) {
            ("vis.next", WriteValue::Trigger) => self.vis_preset = (self.vis_preset + 1) % presets,
            ("vis.previous", WriteValue::Trigger) => {
                self.vis_preset = (self.vis_preset + presets - 1) % presets;
            }
            ("demo.cells.select", WriteValue::Index(index)) => self.segmented_index = index.as_(),
            ("demo.levels.volume", WriteValue::Scalar(value)) => {
                self.levels_volume = value.clamp(0.0, 1.0);
            }
            ("demo.volume" | "player.output.volume", WriteValue::Scalar(value)) => {
                self.volume = value.clamp(0.0, 1.0);
            }
            ("demo.knob.reset", WriteValue::Trigger) => {
                self.demo_write("demo.knob.start", WriteValue::Scalar(consts::KNOB_RESET));
            }
            (id, WriteValue::Scalar(value)) => {
                if let Some(knob) = knob(id) {
                    self.knobs[knob] = value.clamp(0.0, 1.0);
                }
            }
            _ => {}
        }
    }

    /// Whether the application moves a reading on the page it is showing.
    #[must_use]
    pub fn feeds(&self) -> bool {
        Feed::of(self.showing).is_some()
    }

    fn flag(&mut self, id: &str) -> Option<&mut bool> {
        Some(match id {
            "demo.toggle.toggle_on" => &mut self.toggle_on,
            "demo.toggle.toggle_off" => &mut self.toggle_off,
            "demo.checkbox.toggle_on" => &mut self.checkbox_on,
            "demo.checkbox.toggle_off" => &mut self.checkbox_off,
            "demo.chip.toggle_active" => &mut self.chip_active,
            "demo.chip.toggle_inactive" => &mut self.chip_inactive,
            "demo.button.toggle_play" => &mut self.button_play,
            "demo.button.toggle_cue" => &mut self.button_cue,
            "demo.button.toggle_sync" | "deck.transport.toggle_sync" => &mut self.button_sync,
            _ => return None,
        })
    }

    fn fx_read(&self, id: &str, scope: Scope<'_>) -> Option<ReadValue<'static>> {
        Some(match id {
            "gallery.fx.stands" => ReadValue::Bool(scope.get("choice") == Some(self.fx.as_str())),
            "gallery.fx.eq.hidden" => ReadValue::Bool(self.fx != "eq"),
            "gallery.fx.caption" => {
                ReadValue::Text(if self.fx == "sub" { "MONO" } else { "\u{2014}" })
            }
            "demo.fx.mono" if self.fx == "empty" => ReadValue::Scalar(0.5),
            "gallery.fx.name" => ReadValue::Text(match self.fx.as_str() {
                "sub" => "SUB",
                "eq" => "EQ",
                _ => "\u{2014}",
            }),
            _ => return None,
        })
    }

    fn gallery_write(&mut self, id: &str, scope: Scope<'_>, value: WriteValue) {
        match (id, value) {
            ("gallery.skin.select", WriteValue::Trigger) => {
                if let Some(skin) = scope.get("choice") {
                    self.select_skin(skin);
                }
            }
            ("gallery.font.select", WriteValue::Trigger) => {
                if let Some(family) = scope.get("choice") {
                    self.select_font(family);
                }
            }
            ("gallery.module.collapse", WriteValue::Trigger) => {
                if let Some(module) = scope.get("module")
                    && !self.collapsed.remove(module)
                {
                    self.collapsed.insert(module.to_owned());
                }
            }
            ("gallery.rail.open", WriteValue::Trigger) => {
                if let Some(tab) = scope.get("tab") {
                    tab.clone_into(&mut self.rail);
                }
            }
            ("gallery.fx.select", WriteValue::Trigger) => {
                if let Some(choice) = scope.get("choice") {
                    choice.clone_into(&mut self.fx);
                }
            }
            ("gallery.table.select_preset", WriteValue::Index(index)) => {
                self.set_table_preset(index);
            }
            ("gallery.table.toggle_column", WriteValue::Trigger) => {
                if let Some(column) = scope.get("column") {
                    self.toggle_table_column(column);
                }
            }
            ("gallery.table.reset_columns", WriteValue::Trigger) => {
                self.set_table_preset(self.table_preset);
            }
            ("gallery.table.width", WriteValue::Scalar(value)) => {
                if let Some(column) = scope.get("column") {
                    self.set_table_width(column, value);
                }
            }
            ("gallery.sprite.scrub", WriteValue::Scalar(value)) => {
                self.sprite_scrub = value.clamp(0.0, 1.0).as_();
            }
            ("gallery.lottie.scrub", WriteValue::Scalar(value)) => {
                self.lottie_scrub = value.clamp(0.0, 1.0).as_();
            }
            _ => {}
        }
    }

    fn library_write(&mut self, id: &str, value: WriteValue) {
        match (id, value) {
            ("library.select_scope", WriteValue::Index(index)) => self.library_scope = index,
            ("library.select_tree_row", WriteValue::Index(index)) => self.select_tree_row(index),
            ("library.query", WriteValue::Text(query)) => self.library_query = query,
            _ => {}
        }
    }

    fn rebuild_tree(&mut self) {
        self.tree_rows.clear();
        self.tree_visible_indices.clear();
        let mut ancestors = Vec::new();
        for (index, base) in CATALOG.tree.iter().copied().enumerate() {
            let depth = usize::from(base.depth);
            ancestors.truncate(depth);
            let visible = ancestors.iter().all(|expanded| *expanded);
            if visible {
                self.tree_rows.push(TreeRow {
                    expanded: base.expanded.map(|_| self.tree_expanded[index]),
                    selected: index == self.tree_selected,
                    ..base
                });
                self.tree_visible_indices.push(index);
            }
            if base.expanded.is_some() {
                ancestors.push(self.tree_expanded[index]);
            }
        }
    }

    fn select_font(&mut self, family: &str) {
        if let Some(index) = FONT_FAMILIES.iter().position(|named| *named == family) {
            self.active_font = index;
        }
    }

    fn select_skin(&mut self, id: &str) {
        if let Some(index) = skins().iter().position(|skin| skin.id() == id) {
            self.active_skin = index;
        }
    }

    fn select_tree_row(&mut self, index: usize) {
        let Some(base_index) = self.tree_visible_indices.get(index).copied() else {
            return;
        };
        let row = CATALOG.tree[base_index];
        if row.muted {
            return;
        }
        if row.expanded.is_some() {
            self.tree_expanded[base_index] = !self.tree_expanded[base_index];
        } else {
            self.tree_selected = base_index;
        }
        self.rebuild_tree();
    }

    fn set_table_preset(&mut self, index: usize) {
        let Some(columns) = [
            consts::TABLE_LIBRARY,
            consts::TABLE_QUEUE,
            consts::TABLE_MICRO,
        ]
        .get(index)
        .copied() else {
            return;
        };
        self.table_preset = index;
        self.table_columns = columns;
    }

    fn set_table_width(&mut self, name: &str, value: f64) {
        if !consts::table_columns()
            .iter()
            .any(|column| column.id() == name)
        {
            return;
        }
        if value.is_finite() {
            let minimum = f64::from(builtin::skin().table.min_column_width);
            self.table_widths
                .insert(name.to_owned(), value.max(minimum));
        }
    }

    /// Rebuilds the stress page's waveforms at a different bucket count, which
    /// is the one weight of that page a measurement can vary. The gallery shows
    /// the page at its own count; only a harness sweeps it.
    #[cfg(any(test, feature = "mock"))]
    pub fn set_wave_buckets(&mut self, buckets: u16) {
        self.stress = StressState::new(buckets);
    }

    fn shell(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        if let Some(skin) = endpoint.strip_prefix("gallery.skin.") {
            return Some(ReadValue::Bool(skins()[self.active_skin].id() == skin));
        }
        let rest = endpoint.strip_prefix("gallery.font.")?;
        let active = FONT_FAMILIES[self.active_font];
        let value = rest
            .strip_suffix(".hidden")
            .map_or_else(|| active == rest, |family| active != family);
        Some(ReadValue::Bool(value))
    }

    /// Told which page the screen now stands at. A page arriving is a page
    /// opening, so the feed behind it starts where the page does.
    pub fn show(&mut self, page: Page) {
        if self.showing != page {
            self.stress.reset_clock();
        }
        self.showing = page;
    }

    /// The skin the gallery is dressed in, which every host asks for and no
    /// page turn touches.
    #[must_use]
    pub fn skin(&self) -> &'static Skin {
        &skins()[self.active_skin]
    }

    pub fn tick(&mut self) {
        match Feed::of(self.showing) {
            Some(Feed::Bench) => self.stress.tick(),
            Some(Feed::Vis) => self.tick_vis(),
            Some(Feed::Phase) => self.tick_phase(),
            Some(Feed::Clock) => self.tick_clock(),
            None => {}
        }
    }

    fn tick_clock(&mut self) {
        self.motion_clock =
            (self.motion_clock + consts::MOTION_TICK_SECS) % consts::MOTION_CLOCK_PERIOD;
    }

    fn tick_phase(&mut self) {
        self.motion_phase = (self.motion_phase + consts::MOTION_STEP).fract();
    }

    fn tick_vis(&mut self) {
        self.vis_time_secs += consts::VIS_TICK_SECS;
        self.vis_phase += 0.17;
        self.vis_rng = self
            .vis_rng
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        let left_noise: f32 = (self.vis_rng >> 16).as_();
        let right_noise: f32 = (self.vis_rng & 0xffff).as_();
        let scale = f32::from(u16::MAX);
        self.vis_levels = [
            (left_noise / scale)
                .mul_add(0.14, self.vis_phase.sin().abs().mul_add(0.32, 0.42))
                .clamp(0.0, 1.0),
            (right_noise / scale)
                .mul_add(
                    0.12,
                    (self.vis_phase * 1.31).sin().abs().mul_add(0.29, 0.38),
                )
                .clamp(0.0, 1.0),
        ];
    }

    fn toggle_table_column(&mut self, name: &str) {
        let Some(index) = consts::table_columns()
            .iter()
            .position(|column| column.id() == name)
        else {
            return;
        };
        self.table_columns[index] = !self.table_columns[index];
    }

    /// The band split a scoped deck's waveform is read with: deck `b` shows the
    /// four-band split and every other deck the three-band one.
    fn wave_bands(scope: Scope<'_>) -> WaveBands {
        if scope.get("deck") == Some("b") {
            WaveBands::Four
        } else {
            WaveBands::Three
        }
    }

    /// Answers one write a page declares, by the endpoint it names and the
    /// scope the page filled in.
    pub fn write(&mut self, key: &str, value: WriteValue) {
        let (id, scope) = Scope::split(key);
        if value == WriteValue::Trigger
            && let Some(flag) = self.flag(id)
        {
            *flag = !*flag;
            return;
        }
        let mut parts = id.split('.');
        match (parts.next(), parts.next()) {
            (Some("clock"), _) | (Some("deck"), Some("key")) => self.clock.write(id, scope, &value),
            (Some("pivot"), _) => self.pivot.write(id, scope, &value),
            (Some("mixer"), _) => self.mixer.write(id, scope, &value),
            (Some("bench"), _) => self.stress.write(id, &value),
            (Some("ui"), _) => self.menu.write(id, scope, &value),
            (Some("deck"), Some("stream")) => self.quality.write(id, scope, &value),
            (Some("deck"), _) => self.transport.write(id, &value),
            (Some("gallery"), Some("menu")) => self.context.write(id, scope, &value),
            (Some("gallery"), Some("routing")) => self.routing.write(id, scope, &value),
            (Some("gallery"), Some("scene")) => self.scene.write(id, &value),
            (Some("gallery"), _) => self.gallery_write(id, scope, value),
            (Some("library"), _) => self.library_write(id, value),
            (Some("demo" | "vis" | "player"), _) => self.demo_write(id, value),
            (Some("settings"), _) => self.set_binding(id, scope, &value),
            _ => {}
        }
    }
}

impl Reads for DemoReads {
    /// Answers scope-specific fields (menu, context, quality, clock) before generic ones, since
    /// those axes are genuinely per-window, per-module, or per-row. The gallery hosts a single
    /// virtual deck, so every `@scope` suffix resolves to the same state and is dropped.
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        if let Some(value) = self
            .menu
            .get(endpoint)
            .or_else(|| self.context.get(endpoint))
            .or_else(|| self.quality.get(endpoint))
            .or_else(|| self.clock.get(endpoint))
            .or_else(|| self.pivot.get(endpoint))
            .or_else(|| self.routing.get(endpoint))
            .or_else(|| self.scene.get(endpoint))
            .or_else(|| self.mixer.get(endpoint))
        {
            return Some(value);
        }
        let (endpoint, scope) = Scope::split(endpoint);
        if endpoint == "gallery.table.width" {
            return self
                .table_widths
                .get(scope.get("column")?)
                .copied()
                .map(ReadValue::Scalar);
        }
        if let Some(value) = self.stress.get(endpoint) {
            return Some(value);
        }
        if let Some(value) = self.shell(endpoint) {
            return Some(value);
        }
        if let Some(module) = endpoint
            .strip_prefix("ui.module.")
            .and_then(|value| value.strip_suffix(".collapsed"))
        {
            return Some(ReadValue::Bool(self.collapsed.contains(module)));
        }
        if let Some(index) = endpoint
            .strip_prefix("gallery.sprite.frame.")
            .and_then(|index| index.parse::<u8>().ok())
        {
            return Some(ReadValue::Scalar(f64::from(index)));
        }
        if let Some(name) = endpoint.strip_prefix("gallery.table.columns.") {
            let index = consts::table_columns()
                .iter()
                .position(|column| column.id() == name)?;
            return Some(ReadValue::Bool(self.table_columns[index]));
        }
        let value = match endpoint {
            _ if endpoint.starts_with("settings.") => return self.read_setting(endpoint, scope),
            "gallery.motion.phase" => ReadValue::Scalar(f64::from(self.motion_phase)),
            "gallery.motion.clock" => ReadValue::Scalar(f64::from(self.motion_clock)),
            "gallery.sprite.scrub" => ReadValue::Scalar(f64::from(self.sprite_scrub)),
            "gallery.lottie.scrub" => ReadValue::Scalar(f64::from(self.lottie_scrub)),
            "deck.focused" => ReadValue::Bool(true),
            "vis.preset" => ReadValue::Scalar(self.vis_preset.as_()),
            "vis.time" => ReadValue::Scalar(self.vis_time_secs),
            "vis.preset_index" => ReadValue::Text(CATALOG.vis_indices[self.vis_preset]),
            "vis.preset_name" => ReadValue::Text(CATALOG.vis_presets[self.vis_preset]),
            "gallery.footer.tokens_anatomy" => ReadValue::Text(CATALOG.footer_tokens_anatomy),
            "deck.playback.playing" => ReadValue::Bool(self.transport.playing()),
            "deck.playback.position_normalized" => {
                ReadValue::Scalar(self.transport.position_normalized())
            }
            "deck.playback.cached_normalized" => ReadValue::Scalar(consts::CACHED_NORMALIZED),
            "deck.playback.remaining_secs" => {
                ReadValue::Scalar(consts::DURATION_SECS - self.transport.position_secs())
            }
            "deck.playback.position_secs" => ReadValue::Scalar(self.transport.position_secs()),
            "deck.playback.duration_secs" => ReadValue::Scalar(consts::DURATION_SECS),
            "deck.playback.looping" => ReadValue::Bool(self.transport.loop_region().is_some()),
            "deck.playback.reverse" => ReadValue::Bool(self.transport.reverse()),
            "deck.playback.synced" | "demo.button.sync" => ReadValue::Bool(self.button_sync),
            "deck.playback.tempo" => ReadValue::Text(consts::TEMPO),
            "deck.playback.waveform" => ReadValue::Waveform(WaveformView {
                bands: Self::wave_bands(scope),
                beats: &self.wave_beats,
                bpm: Some(consts::BPM_VALUE),
                buckets: &self.waveform,
                cues: self.transport.cues(),
                downbeats: &self.wave_downbeats,
                r#loop: self.transport.loop_region(),
                revision: 0,
                unready: &consts::WAVE_UNREADY,
            }),
            "deck.track.title" | "demo.track.title" => ReadValue::Text(CATALOG.title),
            "deck.track.source_kind" => ReadValue::Text(consts::ON_AIR),
            "demo.track.artist" => ReadValue::Text(CATALOG.artist),
            "engine.load" => ReadValue::Scalar(consts::ENGINE_LOAD),
            "engine.latency" => ReadValue::Text(consts::LATENCY),
            "ui.set.record_time" => ReadValue::Text(consts::RECORD_TIME),
            "deck.view.zoom" => ReadValue::Scalar(self.transport.zoom()),
            "player.output.levels" => ReadValue::Stereo(StereoLevels {
                l: if self.showing == "vis" {
                    self.vis_levels[0]
                } else {
                    0.66
                },
                r: if self.showing == "vis" {
                    self.vis_levels[1]
                } else {
                    0.52
                },
                volume: self.volume.as_(),
            }),
            "player.output.volume" | "demo.volume" => ReadValue::Scalar(self.volume),
            "library.visible_tracks" => ReadValue::Table(CATALOG.rows),
            "library.long_tracks" => ReadValue::Table(CATALOG.long_rows),
            "library.tree" => ReadValue::Tree(&self.tree_rows),
            "library.breadcrumb" => ReadValue::Text(CATALOG.breadcrumb),
            "library.query" => ReadValue::Text(&self.library_query),
            "library.scope" => ReadValue::Scalar(self.library_scope.as_()),
            "deck.playback.remain" => ReadValue::Text(consts::REMAIN),
            "demo.levels" => ReadValue::Stereo(StereoLevels {
                l: 0.66,
                r: 0.52,
                volume: self.levels_volume.as_(),
            }),
            "demo.toggle.on" => ReadValue::Bool(self.toggle_on),
            "demo.toggle.off" => ReadValue::Bool(self.toggle_off),
            "demo.checkbox.on" => ReadValue::Bool(self.checkbox_on),
            "gallery.rail.open" => ReadValue::Bool(scope.get("tab") == Some(self.rail.as_str())),
            "demo.checkbox.off" => ReadValue::Bool(self.checkbox_off),
            "demo.chip.active" => ReadValue::Bool(self.chip_active),
            "demo.chip.inactive" => ReadValue::Bool(self.chip_inactive),
            "demo.deck_tag.master" => ReadValue::Bool(self.deck_tag_master),
            "demo.deck_tag.active" => ReadValue::Bool(self.deck_tag_active),
            "demo.button.play" => ReadValue::Bool(self.button_play),
            "demo.button.cue" => ReadValue::Bool(self.button_cue),
            "demo.cells.segmented" => ReadValue::Scalar(self.segmented_index),
            "gallery.table.preset" => ReadValue::Scalar(self.table_preset.as_()),
            id => {
                return self
                    .fx_read(id, scope)
                    .or_else(|| static_reads::read(id))
                    .or_else(|| knob(id).map(|knob| ReadValue::Scalar(self.knobs[knob])));
            }
        };
        Some(value)
    }

    fn scroll(&self, path: &str) -> Option<&ScrollSnap> {
        (path == "fill/snap").then_some(&self.snap)
    }
}

fn waveform() -> Vec<WaveBucket> {
    let total: f32 = consts::WAVE_BUCKETS.as_();
    (0..consts::WAVE_BUCKETS)
        .map(|index| {
            let phase: f32 = index.as_();
            let phase = phase / total;
            if consts::WAVE_UNREADY
                .iter()
                .any(|hole| phase >= hole[0] && phase < hole[1])
            {
                return WaveBucket::default();
            }
            let envelope = (phase * 18.0).sin().mul_add(0.18, 0.82);
            let beat_step = index % 16;
            let beat_pos: f32 = beat_step.as_();
            let beat_idx = index / 16;
            let in_bar = beat_idx % 4;
            let breakdown = (beat_idx / 16) % 5 == 2;
            let kick = if breakdown {
                0.0
            } else {
                (-beat_pos * 0.45).exp() * 0.94
            };
            let bass = if breakdown {
                0.0
            } else {
                (1.0 - (-beat_pos * 0.32).exp()) * 0.38
            };
            let pad = (phase * 40.0)
                .sin()
                .mul_add(0.08, if breakdown { 0.48 } else { 0.36 });
            let snare = if !breakdown && (in_bar == 1 || in_bar == 3) {
                (-beat_pos * 0.62).exp() * 0.88
            } else {
                0.0
            };
            let hat_pos: f32 = ((index + 8) % 16).as_();
            let hat = (-hat_pos * 0.9).exp() * 0.80;
            let stereo_pad = (phase * 90.0).sin().mul_add(0.12, 0.88);
            let left = [
                kick.max(bass) * envelope,
                pad.max(kick * 0.28) * envelope,
                snare.max(pad * 0.78) * envelope,
                hat.max(snare * 0.36).max(pad * 0.28) * envelope,
            ]
            .map(|value| (value.clamp(0.0, 1.0) * 255.0).round().as_());
            let right = [
                left[0],
                (f32::from(left[1]) * stereo_pad)
                    .round()
                    .clamp(0.0, 255.0)
                    .as_(),
                (f32::from(left[2]) * stereo_pad)
                    .round()
                    .clamp(0.0, 255.0)
                    .as_(),
                left[3],
            ];
            WaveBucket { left, right }
        })
        .collect()
}

fn beat_grid() -> (Vec<f32>, Vec<f32>) {
    let beat_count: usize = (consts::DURATION_SECS * f64::from(consts::BPM_VALUE) / 60.0)
        .floor()
        .as_();
    let beat_count_f: f32 = beat_count.as_();
    let beats: Vec<_> = (0..=beat_count)
        .map(|index| {
            let index: f32 = index.as_();
            index / beat_count_f
        })
        .collect();
    let downbeats = beats.iter().step_by(4).copied().collect();
    (beats, downbeats)
}

fn knob(id: &str) -> Option<usize> {
    consts::KNOBS.iter().position(|knob| *knob == id)
}

struct SettingsDemo {
    on: bool,
    choice: usize,
    number: f64,
    number_text: String,
    text: String,
    path: String,
    list: usize,
}

impl Default for SettingsDemo {
    fn default() -> Self {
        Self {
            on: true,
            choice: 1,
            number: 8.0,
            number_text: "8".to_owned(),
            text: "demo".to_owned(),
            path: "/music".to_owned(),
            list: 0,
        }
    }
}

impl DemoReads {
    fn read_setting(&self, endpoint: &str, scope: Scope<'_>) -> Option<ReadValue<'_>> {
        match endpoint {
            "settings.refusal" => Some(ReadValue::Text("")),
            "settings.restart_pending_hidden" => Some(ReadValue::Bool(true)),
            _ => {
                let key = scope.get("key")?;
                if let Some(name) = endpoint.strip_prefix("settings.value.") {
                    return (name == key).then(|| self.setting_read(key));
                }
                if let Some(name) = endpoint.strip_prefix("settings.text.") {
                    return (name == key).then(|| self.setting_text(key));
                }
                None
            }
        }
    }

    fn set_binding(&mut self, id: &str, scope: Scope<'_>, value: &WriteValue) {
        let Some(key) = scope.get("key") else {
            return;
        };
        let Some(name) = id.strip_prefix("settings.set.") else {
            return;
        };
        if name != key {
            return;
        }
        match (key, value) {
            ("sample.switch", WriteValue::Trigger) => self.settings.on = !self.settings.on,
            ("sample.choice", WriteValue::Index(index)) => {
                self.settings.choice = (*index).min(consts::CHOICES.len().saturating_sub(1));
            }
            ("sample.list", WriteValue::Index(index)) => {
                self.settings.list = (*index).min(consts::LISTS.len().saturating_sub(1));
            }
            ("sample.number", WriteValue::Scalar(number)) => self.set_number(*number),
            ("sample.number", WriteValue::Step(step)) => {
                self.set_number(self.settings.number + f64::from(*step));
            }
            ("sample.text", WriteValue::Text(text)) => self.settings.text.clone_from(text),
            ("sample.path", WriteValue::Text(text)) => self.settings.path.clone_from(text),
            _ => {}
        }
    }

    fn set_number(&mut self, number: f64) {
        self.settings.number = number;
        let text = format!("{number:.4}");
        self.settings.number_text = text.trim_end_matches('0').trim_end_matches('.').to_owned();
    }

    fn setting_read(&self, key: &str) -> ReadValue<'_> {
        match key {
            "sample.switch" => ReadValue::Bool(self.settings.on),
            "sample.choice" => ReadValue::Scalar(self.settings.choice.as_()),
            "sample.number" => ReadValue::Scalar(self.settings.number),
            "sample.text" => ReadValue::Text(&self.settings.text),
            "sample.path" => ReadValue::Text(&self.settings.path),
            _ => ReadValue::Text(""),
        }
    }

    fn setting_text(&self, key: &str) -> ReadValue<'_> {
        match key {
            "sample.switch" => ReadValue::Text(if self.settings.on { "true" } else { "false" }),
            "sample.choice" => ReadValue::Text(label_at(&consts::CHOICES, self.settings.choice)),
            "sample.number" => ReadValue::Text(&self.settings.number_text),
            "sample.text" => ReadValue::Text(&self.settings.text),
            "sample.path" => ReadValue::Text(&self.settings.path),
            "sample.list" => ReadValue::Text(label_at(&consts::LISTS, self.settings.list)),
            _ => ReadValue::Text(""),
        }
    }
}

fn label_at(labels: &'static [&str], index: usize) -> &'static str {
    labels
        .first()
        .map_or("", |first| labels.get(index).copied().unwrap_or(first))
}

/// Every shipped skin, with the assets page dressed as a rack. The page shows
/// the rack rails, and the nav keeps the plain bar.
///
/// # Panics
/// Panics when a shipped skin does not resolve again, which is a broken
/// checkout rather than a runtime condition.
#[must_use]
pub fn skins() -> &'static [Skin] {
    static SKINS: LazyLock<Vec<Skin>> = LazyLock::new(|| {
        builtin::skins()
            .iter()
            .zip(builtin::SKIN_PATHS)
            .map(|(skin, path)| {
                let mut document = skin.document().clone();
                let page = document.overrides.entry("assets/page".to_owned());
                let scroll = &mut page.or_default().scroll;
                scroll.get_or_insert_default().style = Some(ScrollStyle::Rack);
                let origin = SourceUri(path.to_owned());
                Skin::resolve(document, builtin::text_doc(), &origin, &builtin::resolver())
                    .unwrap_or_else(|error| panic!("shipped skin {path} must resolve: {error}"))
            })
            .collect()
    });
    &SKINS
}
