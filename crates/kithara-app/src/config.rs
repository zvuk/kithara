use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
    path::PathBuf,
};

#[cfg(feature = "gui")]
use kithara::ui::source::UiConfig;
use kithara::{
    analysis::BeatAnalysisConfig,
    audio::AudioConfigPatch,
    download::Downloader,
    drm::KeyProcessorRegistry,
    file::FileConfigPatch,
    hls::HlsConfigPatch,
    net::{Headers, HttpClient},
    platform::{CancelToken, sync::Arc},
    play::{PlaybackResamplerBackend, policy::DomainKeyPolicy},
    queue::QueueConfigPatch,
    warp::WarpConfig,
    worker::{DispatcherConfigPatch, Worker},
};
use kithara_config::Config;
use kithara_derive::Patch;
use url::Url;

#[cfg(feature = "broadcast")]
use crate::pools::AppPools;
use crate::{
    pools::{AppStore, AppWorker},
    theme::{Palette, PalettePatch},
};

#[cfg(feature = "broadcast")]
/// Feature-selected live broadcast configuration.
pub type AppBroadcastConfig = kithara::broadcast::BroadcastConfig<AppPools>;

#[cfg(not(feature = "broadcast"))]
/// Empty broadcast configuration for builds without the service.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct AppBroadcastConfig;

/// App-owned snapshot of one DRM policy and its ordinary resolver registry.
#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[non_exhaustive]
#[fieldwork(opt_in, get)]
pub struct AppDrm {
    policy: Arc<DomainKeyPolicy>,
    #[field(get)]
    registry: KeyProcessorRegistry,
}

impl AppDrm {
    /// Register one immutable domain policy and retain the same policy for
    /// resource-header selection.
    #[must_use]
    pub fn new(policy: DomainKeyPolicy) -> Self {
        let policy = Arc::new(policy);
        let mut registry = KeyProcessorRegistry::new();
        registry.register(policy.clone());
        Self { policy, registry }
    }

    /// Return resource headers selected by the same registered policy.
    #[must_use]
    pub fn resource_headers(&self, url: &Url) -> Option<Headers> {
        self.policy.resource_headers(url)
    }
}

/// Application configuration passed to the GUI frontend.
///
/// Shared owners and the downloader are mandatory; product knobs carry the
/// crate's own defaults, which the configuration document patches through
/// [`AppConfigPatch`].
#[derive(Clone, Config, Patch)]
#[config(builder(state_mod(vis = "pub")), fields(value))]
#[non_exhaustive]
pub struct AppConfig {
    /// App-owned DRM policy and its opaque key-request registry.
    #[config(skip = "owned by the app DRM registry", patch(skip))]
    pub drm: AppDrm,
    /// The one HTTP client the downloader and the library sources share.
    #[config(skip = "shared by the downloader and the library sources", patch(skip))]
    pub net: HttpClient,
    /// App-wide shared asset store.
    #[config(skip = "owned by the app asset store", patch(skip))]
    pub store: AppStore,
    /// Source beat-analysis tunables.
    #[config(
        skip = "transferred to the analysis service",
        builder(default),
        patch(skip)
    )]
    pub beat_analysis: BeatAnalysisConfig<PlaybackResamplerBackend>,
    /// Fixed source duration covered by one progressive analysis chunk.
    #[config(builder(default = NonZeroU32::new(16).unwrap_or(NonZeroU32::MIN)))]
    pub analysis_chunk_seconds: NonZeroU32,
    /// One playback worker shared by every deck in this app session.
    #[config(skip = "owned by the app playback worker", patch(skip))]
    pub worker: AppWorker,
    /// Optional base runtime shared by playback, analysis, and app-owned
    /// background dispatchers. Production supplies one; focused consumers may
    /// let each domain worker own its standalone base.
    #[config(skip = "transferred to app domain workers", patch(skip))]
    pub base_worker: Option<Worker>,
    /// App master cancel. Single owner for the whole app subtree; the
    /// queue, player, stores, and UI listener all derive children from
    /// it (see `main.rs`). The chain flag reaches the playback worker and HLS
    /// coord lock-free `is_cancelled()` reads; every subsystem derives its
    /// own [`CancelToken::child`] from this consumer-top master.
    #[config(skip = "root of the app cancellation tree", patch(skip))]
    pub shutdown: CancelToken,
    /// Shared HTTP downloader for every track.
    #[config(skip = "owned by the app downloader", patch(skip))]
    pub downloader: Downloader,
    /// Color palette for the UI. A document names it under `app.palette`,
    /// one color at a time.
    #[config(builder(default), patch(nested))]
    pub palette: Palette,
    /// What the document's `audio:` section says about every track's audio
    /// pipeline, carried as a patch because no `AudioConfig` exists until a
    /// track does. Reached through `audio`, not through [`AppConfigPatch`].
    #[config(builder(default), patch(skip))]
    pub audio: AudioConfigPatch,
    #[config(patch(skip))]
    pub preload_chunks: Option<NonZeroUsize>,
    /// Rendered lead of each lane behind its reader's packet, in render
    /// quanta counted in frames.
    #[config(patch(skip))]
    pub audio_buffer_chunks: Option<NonZeroUsize>,
    #[config(builder(default = WarpConfig::builder().build()), patch(skip))]
    pub warp: WarpConfig,
    /// What the document's `hls:` section says about every HLS track. Carried
    /// as a patch for the same reason [`AppConfig::audio`] is.
    #[config(builder(default), patch(skip))]
    pub hls: HlsConfigPatch,
    /// What the document's `file:` section says about every file track.
    /// Carried as a patch for the same reason [`AppConfig::audio`] is.
    #[config(builder(default), patch(skip))]
    pub file: FileConfigPatch,
    /// UI-level knobs threaded into every compiled document, including the
    /// draw-pool limits [`UiConfig::draw_buffers`] is built from. A document
    /// reaches these through `ui` and `draw_pool` — the same as
    /// [`AppConfig::audio`] is reached through `audio` — not through
    /// [`AppConfigPatch`].
    #[cfg(feature = "gui")]
    #[config(builder(default), patch(skip))]
    pub ui: UiConfig,
    /// Log filter directives.
    #[config(builder(default))]
    pub log_directives: Vec<String>,
    /// Audio file URLs or paths to play.
    #[config(
        skip = "transferred to queue construction",
        builder(default),
        patch(skip)
    )]
    pub tracks: Vec<String>,
    /// Complete live-broadcast construction config for this app session. The
    /// document's `broadcast:` section is applied to it in `main`, where the
    /// worker and pools it is built from exist; nothing here carries a second
    /// spelling of those knobs.
    #[config(skip = "transferred to the broadcast owner", patch(skip))]
    pub broadcast: Option<AppBroadcastConfig>,
    /// Native peak columns folded into each waveform bucket.
    #[config(builder(default = NonZeroU32::MIN))]
    pub waveform_fold: NonZeroU32,
    /// Command endpoint to the core preferences file owner.
    #[cfg(not(target_arch = "wasm32"))]
    #[config(skip = "owned by the preferences writer", patch(skip))]
    pub preferences: Option<crate::document::PreferenceWriter>,
    /// The two layers the settings window reads: the document this
    /// application was configured with, and the preferences written over it.
    #[config(builder(default), skip = "read by the settings window", patch(skip))]
    pub settings: crate::document::SettingsSource,
    /// Band count of the EQ layout every deck's player graph is built with.
    #[config(builder(default = 3))]
    pub eq_bands: usize,
    /// Output rate this application asks its audio session for. `None` leaves
    /// the Host settings' own default standing: the Host owns the product default
    /// and refuses a player whose rate disagrees, so this names an override
    /// and every deck's player still reads the rate back off the Host.
    pub sample_rate: Option<NonZeroU32>,
    /// Native output callback size the audio session is asked for. `None`
    /// leaves the backend's own block size in place.
    pub output_block_frames: Option<NonZeroU32>,
    /// Where this application reads its UI package from. What is found there
    /// is laid over the documents this build carries, so the interface can be
    /// changed without a rebuild. A path that does not exist means no package
    /// was laid out and the build's own documents draw; `None` means this
    /// configuration names no package at all.
    ///
    /// Three sources name it, most specific first: `--ui-package` on the
    /// command line, then the document's `app.ui_package`, then the package a
    /// release lays out beside the executable.
    pub ui_package: Option<PathBuf>,
    /// What the document's `queue:` section says about every deck's queue,
    /// carried as a patch for the same reason [`AppConfig::player`] is.
    #[config(builder(default), patch(skip))]
    pub queue: QueueConfigPatch,
    /// Live heap a debug build tolerates before it prints the allocating
    /// stack and aborts. `0` lifts the ceiling. A release build installs no
    /// counting allocator, so this is read only under `debug_assertions`.
    #[config(builder(default = crate::memory::DEFAULT_LIMIT_BYTES))]
    pub memory_limit_bytes: usize,
    /// What the document's `dispatcher:` section says about the background
    /// dispatchers the app builds, carried as a patch for the same reason
    /// [`AppConfig::player`] is: each construction site keeps its own thread
    /// name and lays this over the rest.
    #[config(builder(default), patch(skip))]
    pub dispatcher: DispatcherConfigPatch,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("AppConfig");
        builder
            .field("drm", &self.drm)
            .field("palette", &self.palette)
            .field("log_directives", &self.log_directives)
            .field("tracks", &self.tracks)
            .field("worker", &self.worker)
            .field(
                "base_worker_cancelled",
                &self.base_worker.as_ref().map(Worker::is_cancelled),
            )
            .field("broadcast", &self.broadcast)
            .field("waveform_fold", &self.waveform_fold)
            .field("eq_bands", &self.eq_bands)
            .field("sample_rate", &self.sample_rate)
            .field("output_block_frames", &self.output_block_frames)
            .field("beat_analysis", &self.beat_analysis)
            .field("analysis_chunk_seconds", &self.analysis_chunk_seconds)
            .field("audio", &self.audio)
            .field("hls", &self.hls)
            .field("file", &self.file)
            .field("queue", &self.queue)
            .field("dispatcher", &self.dispatcher);
        #[cfg(feature = "gui")]
        builder.field("ui", &self.ui);
        builder.finish_non_exhaustive()
    }
}

#[cfg(test)]
mod document_tests {
    use std::path::PathBuf;

    use kithara_test_utils::kithara;

    use super::AppConfigPatch;
    use crate::theme::{Palette, Rgb};

    /// One named color is written and the other fifteen keep the theme's own.
    #[kithara::test(native)]
    fn a_palette_section_repaints_only_the_colors_it_names() {
        let mut palette = Palette::default();
        let untouched = palette.bg;

        let patch: AppConfigPatch = serde_yaml_ng::from_str("palette:\n  accent: [10, 20, 30]\n")
            .expect("the document types");
        palette.apply(patch.palette);

        assert_eq!(palette.accent, Rgb(10, 20, 30));
        assert_eq!(
            palette.bg, untouched,
            "a color the document never named keeps the theme's own"
        );
    }

    /// `Rgb` is a three-byte tuple, so a document naming two channels is
    /// refused rather than padded with a zero.
    #[kithara::test(native)]
    fn a_color_short_of_a_channel_is_refused() {
        serde_yaml_ng::from_str::<AppConfigPatch>("palette:\n  accent: [10, 20]\n")
            .expect_err("a two-channel color is not one this palette can hold");
    }

    #[kithara::test(native)]
    fn the_document_names_the_ui_package() {
        let patch: AppConfigPatch =
            serde_yaml_ng::from_str("ui_package: /opt/kithara/ui\n").expect("the document types");

        assert_eq!(patch.ui_package, Some(PathBuf::from("/opt/kithara/ui")));
    }
}
