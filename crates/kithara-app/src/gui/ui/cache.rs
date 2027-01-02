use std::collections::BTreeMap;

use kithara::{
    analysis::Waveform,
    platform::tokio::runtime::Handle,
    play::{CrossfadeLength, Pitch, SyncStatus},
    ui::{draw::Pt, render::WaveBucket},
};
use num_traits::cast::ToPrimitive;

use super::{artwork::Artwork, modules::Modules, window::WindowState};
use crate::{
    analysis::{ArtifactId, TrackArtifacts},
    deck::{DeckSet, TempoPercent},
    engine::{DeckSnapshot, EngineSnapshot},
    gui::{open_url::OpenUrlState, view::track_subtitle},
};

mod consts {
    pub(super) const MINUS_SIGN: char = '\u{2212}';
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct ViewCache {
    pub(in crate::gui) modules: Modules,
    pub(in crate::gui) stage: StageView,
    pub(in crate::gui) window: WindowState,
    pub(in crate::gui) rack_slot: usize,
    pub(in crate::gui) master_bpm: String,
    pub(in crate::gui) crossfade_duration: String,
    #[field(get, vis = "pub(in crate::gui)", copy)]
    layout: DeckLayout,

    decks: BTreeMap<&'static str, DeckCache>,

    #[field(get, vis = "pub(crate)", copy)]
    focus_deck: &'static str,
    #[field(get, set, vis = "pub(in crate::gui)")]
    pointer: Option<Pt>,
    #[field(get, set, vis = "pub(in crate::gui)")]
    os_drop_hover: Option<&'static str>,
    #[field(get, set, vis = "pub(in crate::gui)")]
    notice: Option<String>,
    pub(in crate::gui) open_url: OpenUrlState,
}

impl Default for ViewCache {
    fn default() -> Self {
        let layout = DeckLayout::default();

        Self {
            modules: Modules::default(),
            stage: StageView::default(),
            window: WindowState::default(),
            rack_slot: 0,
            master_bpm: String::new(),
            crossfade_duration: String::new(),
            decks: BTreeMap::new(),
            focus_deck: layout.letters()[0],
            layout,
            pointer: None,
            os_drop_hover: None,
            notice: None,
            open_url: OpenUrlState::default(),
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub(in crate::gui) struct StageView {
    pub(in crate::gui) preset: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::gui) enum DeckLayout {
    Single,
    #[default]
    Dual,
}

impl DeckLayout {
    pub(in crate::gui) const fn from_decks(decks: usize) -> Option<Self> {
        match decks {
            1 => Some(Self::Single),
            2 => Some(Self::Dual),
            _ => None,
        }
    }

    pub(in crate::gui) const fn label(self) -> &'static str {
        match self {
            Self::Single => "1 DECK",
            Self::Dual => "2 DECKS",
        }
    }

    pub(in crate::gui) const fn letters(self) -> &'static [&'static str] {
        match self {
            Self::Single => DeckSet::LETTERS.split_at(1).0,
            Self::Dual => &DeckSet::LETTERS,
        }
    }
}

#[derive(Default)]
pub(in crate::gui) struct DeckCache {
    pub(in crate::gui) artwork: Artwork,
    pub(in crate::gui) view: DeckViewState,
    pub(in crate::gui) bpm: String,
    pub(in crate::gui) quality: String,
    pub(in crate::gui) remain: String,
    pub(in crate::gui) subtitle: String,
    pub(in crate::gui) sync_status: String,
    pub(in crate::gui) tempo: String,
    pub(in crate::gui) transpose: String,
    pub(in crate::gui) wave: Vec<WaveBucket>,
    pub(in crate::gui) wave_revision: u64,
    wave_src: Option<ArtifactId>,
}

#[derive(Default)]
pub(in crate::gui) struct DeckViewState {
    pub(in crate::gui) zoom: Option<f64>,
}

impl ViewCache {
    pub(in crate::gui) fn focus(&mut self, letter: &str) {
        if let Some(laid_out) = self.layout.letters().iter().find(|laid| **laid == letter) {
            self.focus_deck = laid_out;
        }
    }

    pub(crate) fn refresh(&mut self, snapshot: &EngineSnapshot, runtime: &Handle) {
        self.decks
            .retain(|letter, _| snapshot.lettered(letter).is_some());

        for deck in &snapshot.decks {
            self.decks
                .entry(deck.letter)
                .or_default()
                .refresh(deck, runtime);
        }

        self.master_bpm = format!("{:.2}", f64::from(snapshot.host_settings.tempo()));
        self.crossfade_duration = match snapshot.mix.crossfade_length {
            CrossfadeLength::Seconds(seconds) => seconds.to_string(),
            CrossfadeLength::Bars(bars) => bars.to_string(),
        };
        self.window.refresh(self.layout, &self.modules);
    }

    pub(in crate::gui) fn set_layout(&mut self, layout: DeckLayout) {
        self.layout = layout;
        if !layout.letters().contains(&self.focus_deck) {
            self.focus_deck = layout.letters()[0];
        }
    }

    #[cfg(test)]
    pub(in crate::gui) fn with_decks(letters: &[&'static str]) -> Self {
        let mut cache = Self::default();

        for letter in letters {
            cache.decks.insert(letter, DeckCache::default());
        }

        cache
    }

    delegate::delegate! {
        to self.decks {
            #[call(get)]
            pub(in crate::gui) fn deck(&self, letter: &str) -> Option<&DeckCache>;
            #[call(get_mut)]
            pub(in crate::gui) fn deck_mut(&mut self, letter: &str) -> Option<&mut DeckCache>;
        }
    }
}

impl DeckCache {
    fn refresh(&mut self, deck: &DeckSnapshot, runtime: &Handle) {
        self.artwork.refresh(
            deck.current_track_index
                .and_then(|index| deck.tracks.get(index))
                .and_then(|track| track.metadata().artwork.as_ref()),
            runtime,
        );
        let displayed_speed = if deck.published.is_some() {
            deck.actual_speed()
        } else {
            Some(deck.speed)
        };
        self.tempo = format_tempo(displayed_speed);
        self.transpose = format_transpose(
            deck.warp_controls_available
                .then(|| deck.settings.controls().pitch()),
        );
        self.bpm = format_bpm(deck.analysis.bpm, displayed_speed);
        self.remain = format_remain(deck);
        self.sync_status = format_sync(deck);
        let base_subtitle = track_subtitle(deck);
        self.subtitle = if self.sync_status != "SYNC OFF" {
            format!("{} \u{b7} {base_subtitle}", self.sync_status)
        } else {
            base_subtitle
        };
        self.quality = format_quality(deck);
        self.refresh_wave(deck.analysis.artifacts.as_ref());
    }

    fn refresh_wave(&mut self, analysis: Option<&TrackArtifacts>) {
        let wave = analysis.and_then(TrackArtifacts::waveform);
        let src = analysis.and_then(TrackArtifacts::waveform_id);
        if src == self.wave_src {
            return;
        }
        self.wave_src = src;
        self.wave_revision = self.wave_revision.wrapping_add(1);
        self.wave.clear();
        if let Some(wave) = wave {
            self.wave.extend(waveform_buckets(wave));
        }
    }
}

fn format_quality(deck: &DeckSnapshot) -> String {
    let stream = &deck.stream;
    let rung = stream.current.or(stream.selected).and_then(|index| {
        stream
            .variants
            .iter()
            .find(|variant| variant.index == index)
    });
    let label = stream
        .current_label
        .as_deref()
        .or_else(|| rung.map(|rung| rung.label.as_str()));
    match (stream.is_auto, label) {
        (true, Some(label)) => format!("AUTO\u{b7}{label}"),
        (true, None) => "AUTO".to_owned(),
        (false, Some(label)) => label.to_owned(),
        (false, None) => String::new(),
    }
}

fn format_sync(deck: &DeckSnapshot) -> String {
    match deck.sync().map(|sync| sync.status) {
        Some(SyncStatus::Off) => "SYNC OFF".to_owned(),
        Some(SyncStatus::WaitingForGrid { .. }) => "SYNC WAITING".to_owned(),
        Some(SyncStatus::Preparing) => "SYNC PREPARING".to_owned(),
        Some(SyncStatus::Scheduled { at }) => format!("SYNC AT {}", i64::from(at)),
        Some(SyncStatus::Correcting { .. }) => "SYNC CORRECTING".to_owned(),
        Some(SyncStatus::On) => {
            if deck.sync_actual() {
                "SYNC ON".to_owned()
            } else {
                "SYNC PREPARING".to_owned()
            }
        }
        Some(SyncStatus::Unsyncable) => "SYNC UNAVAILABLE".to_owned(),
        None if deck.sync_requested() => "SYNC REQUESTED".to_owned(),
        None => "SYNC OFF".to_owned(),
    }
}

fn format_tempo(speed: Option<f32>) -> String {
    const EM_DASH: char = '\u{2014}';

    speed.map_or_else(
        || EM_DASH.to_string(),
        |speed| {
            let tenths = (f32::from(TempoPercent::at_speed(speed)) * 10.0).round();
            format!("{:+.1}%", tenths / 10.0 + 0.0)
        },
    )
}

fn pitch_shift(pitch: Option<Pitch>) -> i8 {
    pitch.map_or(0, |(Pitch::Vinyl { shift } | Pitch::Held { shift })| {
        i8::from(shift)
    })
}

fn format_transpose(pitch: Option<Pitch>) -> String {
    match pitch_shift(pitch) {
        0 => String::new(),
        up if up > 0 => format!("+{up}"),
        down => format!("{}{}", consts::MINUS_SIGN, down.unsigned_abs()),
    }
}

fn format_bpm(source: Option<f32>, speed: Option<f32>) -> String {
    const EM_DASH: char = '\u{2014}';

    match (source, speed) {
        (Some(bpm), Some(speed)) => format!("{:.1}", bpm * speed),
        _ => EM_DASH.to_string(),
    }
}

fn format_remain(deck: &DeckSnapshot) -> String {
    let (duration, position) = if deck.published.is_some() {
        (
            deck.published_duration().unwrap_or(0.0),
            deck.actual_position().unwrap_or(0.0),
        )
    } else {
        (deck.duration, deck.position)
    };
    let left = (duration - position).max(0.0);
    let total = left.floor().to_u64().unwrap_or(0);
    format!("{}{:02}:{:02}", consts::MINUS_SIGN, total / 60, total % 60)
}

fn waveform_buckets(wave: &Waveform) -> impl Iterator<Item = WaveBucket> + '_ {
    wave.quantized_buckets()
        .iter()
        .copied()
        .map(WaveBucket::from)
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use ::kithara::{
        abr::AbrMode,
        analysis::Bucket,
        net::Headers,
        platform::{
            CancelToken,
            sync::{Arc, Mutex},
            time::Duration,
            tokio::{sync::watch, task},
        },
        play::TrackSettings,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        analysis::{AnalysisHandle, fixtures},
        mix::MixStrip,
        state::{AbrVariant, UiState, listen},
        waveform::TrackAnalysis,
    };

    #[kithara::test(native, tokio)]
    async fn a_revision_offered_to_an_entry_redraws_the_deck_waveform() {
        let cancel = CancelToken::root();
        let (host, queue) = fixtures::queue_off().await;
        let (track_id, source) = fixtures::track(&host, 1, "file:///tmp/track-1.mp3").await;
        let config = fixtures::app_config(&cancel, fixtures::memory_store());
        let mut entry = fixtures::entry(&config, queue.clone(), track_id, source);
        let state = Arc::new(Mutex::new(UiState::new(&queue)));
        let (analysis, mut requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
        task::spawn(listen(
            queue.clone(),
            Arc::clone(&state),
            cancel.clone(),
            queue.subscribe(),
            analysis,
            fixtures::grid_post(&host).await,
        ));
        let (asked, reply) = fixtures::next_subscribe(&mut requests).await;
        assert_eq!(asked, track_id);
        assert!(reply.send(entry.subscribe()).is_ok());
        let mut cache = DeckCache::default();
        cache.refresh_wave(state.lock().analysis.as_ref());
        let before = cache.wave_revision;

        let published = fixtures::snapshot("track".into(), 1, 1_000, fixtures::fingerprint(), None);
        assert!(entry.offer(fixtures::progress(published)));
        fixtures::wait_for_revision(&state, 1).await;

        cache.refresh_wave(state.lock().analysis.as_ref());
        assert_ne!(
            cache.wave_revision, before,
            "the deck draws the revision the entry published"
        );
        cancel.cancel();
        host.close().await;
    }

    fn wave_of(height: f32) -> Waveform {
        Waveform::try_new(vec![Bucket::new([height; 4], [height; 4])], NonZeroU64::MIN)
            .expect("hand-built buckets are valid")
    }

    #[kithara::test]
    fn waveform_buckets_copy_every_quantized_band_and_side() {
        let wave = Waveform::try_new(
            vec![Bucket::new(
                [1.0, 0.25, 0.75, 0.125],
                [0.5, 0.375, 0.1875, 0.0625],
            )],
            NonZeroU64::MIN,
        )
        .unwrap();
        let buckets: Vec<_> = waveform_buckets(&wave).collect();
        assert_eq!(
            buckets,
            vec![WaveBucket {
                left: [255, 64, 191, 32],
                right: [128, 96, 48, 16]
            }]
        );
    }

    fn revision(revision: u64, wave: Waveform) -> TrackArtifacts {
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token("fixture".into())
            .revision(revision)
            .source_sample_rate(NonZeroU32::new(44_100).expect("fixture rate is non-zero"))
            .waveform(wave)
            .build()
            .into()
    }

    #[kithara::test]
    fn the_deck_names_the_run_of_buckets_it_just_wrote() {
        let mut cache = DeckCache::default();
        let quiet = revision(1, wave_of(0.125));

        cache.refresh_wave(Some(&quiet));
        let named = cache.wave_revision;

        cache.refresh_wave(Some(&quiet));
        assert_eq!(cache.wave_revision, named, "nothing was written");

        cache.refresh_wave(Some(&revision(2, wave_of(0.5))));
        assert_ne!(
            cache.wave_revision, named,
            "a new run of buckets was written"
        );
    }

    #[kithara::test]
    fn the_deck_cache_follows_the_revision_not_the_bucket_address() {
        let mut cache = DeckCache::default();
        let wave = wave_of(0.125);

        cache.refresh_wave(Some(&revision(1, wave.clone())));
        let named = cache.wave_revision;

        cache.refresh_wave(Some(&revision(2, wave)));
        assert_ne!(
            cache.wave_revision, named,
            "the same bucket store under a new revision is a new run"
        );
    }

    #[kithara::test]
    fn a_speed_just_under_one_reads_as_no_tempo_change() {
        assert_eq!(format_tempo(Some(1.0 - f32::EPSILON)), "+0.0%");
        assert_eq!(format_tempo(Some(1.05)), "+5.0%");
        assert_eq!(format_tempo(None), "\u{2014}");
    }

    #[kithara::test]
    fn dropping_the_track_names_the_empty_run() {
        let mut cache = DeckCache::default();
        cache.refresh_wave(Some(&revision(1, wave_of(0.5))));
        let named = cache.wave_revision;

        cache.refresh_wave(None);

        assert!(cache.wave.is_empty());
        assert_ne!(cache.wave_revision, named, "the empty run is a run too");
    }

    fn shown(ui: &UiState, catalogue: Option<&kithara_app_library::Playable>) -> DeckSnapshot {
        DeckSnapshot::builder()
            .id(::kithara::warp::BeatGridId::allocate().expect("a fixture deck id"))
            .letter("a")
            .strip(MixStrip::new(0, 1))
            .eq_bands(Vec::new())
            .tempo(TempoPercent::DEFAULT)
            .settings(TrackSettings::default())
            .warp_controls_available(true)
            .state(ui)
            .maybe_catalogue(catalogue)
            .build()
    }

    fn ladder() -> Vec<AbrVariant> {
        vec![
            AbrVariant {
                index: 0,
                label: "128k".to_owned(),
                detail: "128 kbps \u{b7} AAC".to_owned(),
            },
            AbrVariant {
                index: 1,
                label: "320k".to_owned(),
                detail: "320 kbps \u{b7} AAC".to_owned(),
            },
        ]
    }

    #[kithara::test]
    fn the_cell_marks_the_rung_the_ladder_chose_and_names_the_one_the_user_pinned() {
        let mut ui = UiState::empty();
        ui.abr_variants = ladder();
        ui.current_variant = Some(1);

        assert_eq!(format_quality(&shown(&ui, None)), "AUTO\u{b7}320k");

        ui.abr_mode = Some(AbrMode::manual(0));
        ui.current_variant = Some(0);

        assert_eq!(format_quality(&shown(&ui, None)), "128k");
    }

    #[kithara::test]
    fn a_stream_with_no_rung_yet_still_reports_its_mode() {
        let ui = UiState::empty();

        assert_eq!(format_quality(&shown(&ui, None)), "AUTO");
    }

    #[kithara::test(native, tokio)]
    async fn catalogue_quality_follows_the_accepted_source_and_available_choices() {
        use kithara_app_library::{Playable, PlaybackChoice};

        let (host, queue) = fixtures::queue_off().await;
        fixtures::track(&host, 1, "https://media.example/high.mp3").await;
        let mut ui = UiState::empty();
        ui.tracks = queue.tracks();
        ui.current_track_index = Some(0);
        ui.abr_variants = ladder();
        ui.current_variant = Some(1);
        let mut catalogue = Playable::new("https://media.example/high.mp3".to_owned());
        catalogue.identity = Some("zvuk:track:1".to_owned());
        catalogue.choices = [
            ("https://media.example/master.m3u8", "AUTO", true),
            ("https://media.example/high.mp3", "MP3 High", false),
            ("https://media.example/lossless.flac", "FLAC", false),
        ]
        .into_iter()
        .map(|(source, label, adaptive)| PlaybackChoice {
            headers: Headers::default(),
            source: source.parse().unwrap(),
            label: label.to_owned(),
            adaptive,
        })
        .collect();
        catalogue.validate().unwrap();
        for (index, expected) in [(0, "AUTO\u{b7}320k"), (1, "MP3 High"), (2, "FLAC")] {
            ui.tracks[0].url = Some(catalogue.choices[index].source.to_string());
            let deck = shown(&ui, Some(&catalogue));
            assert_eq!(format_quality(&deck), expected);
            assert_eq!(deck.stream.selected, (index != 0).then_some(index));
            assert!(deck.stream.auto_available);
            assert_eq!(
                deck.stream
                    .variants
                    .iter()
                    .map(|variant| variant.index)
                    .collect::<Vec<_>>(),
                [1, 2]
            );
        }
        ui.tracks[0].source_changing = true;
        let deck = shown(&ui, Some(&catalogue));
        assert!(deck.stream.busy);
        assert_eq!(format_quality(&deck), "FLAC");
        ui.tracks[0].source_changing = false;
        ui.tracks[0].source_failed = true;
        assert!(shown(&ui, Some(&catalogue)).stream.failed);
        catalogue.choices.remove(0);
        assert!(!shown(&ui, Some(&catalogue)).stream.auto_available);
        host.close().await;
    }

    #[kithara::test]
    fn a_layout_answers_to_the_deck_count_the_menu_names() {
        for layout in [DeckLayout::Single, DeckLayout::Dual] {
            assert_eq!(DeckLayout::from_decks(layout.letters().len()), Some(layout));
        }

        assert_eq!(DeckLayout::from_decks(3), None);
    }
}
