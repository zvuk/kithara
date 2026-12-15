use std::{
    collections::BTreeMap,
    fs, io, mem,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

#[cfg(feature = "broadcast")]
use kithara::broadcast::BroadcastConfigPatch;
#[cfg(feature = "gui")]
use kithara::bufpool::PoolError;
#[cfg(feature = "gui")]
use kithara::ui::{
    draw::DrawBuffers,
    source::{DrawPoolLimits, UiConfig},
};
use kithara::{
    analysis::{BeatAnalysisConfig, BeatAnalysisConfigPatchError},
    assets::{AssetLayoutRegistry, AssetStoreConfigPatch, FlushPolicyPatch, StorageBackend},
    audio::AudioConfigPatch,
    download::DownloaderConfigPatch,
    file::FileConfigPatch,
    hls::HlsConfigPatch,
    net::NetOptionsPatch,
    play::{PlayWorkerConfigPatch, PlaybackResamplerBackend, policy::DomainKeyPolicy},
    queue::QueueConfigPatch,
    warp::WarpConfigPatch,
    worker::{DispatcherConfigPatch, WorkerConfigPatch},
};
use kithara_app_document::merge;
use kithara_app_library::{KeyAccess, Secrets};
use serde_yaml_ng::Value;

use super::{
    env::{MissingEnv, expand},
    layouts::asset_layouts,
    policy::{PolicyError, drm_policy},
    preferences::Preferences,
    schema::Document,
};
use crate::{
    baked::{BAKED_DOCUMENT, secret},
    config::AppConfigPatch,
    pools::PoolsSection,
};

mod consts {
    /// Path the baked document is reported under in parse errors.
    pub(super) const BAKED_PATH: &str = "<baked app.yaml>";
}

/// The configuration this process runs on, and the document it came from.
#[derive(Clone)]
#[non_exhaustive]
#[derive(derive_more::Debug)]
pub struct Config {
    #[debug(skip)]
    document: Document,
    overlay: Option<PathBuf>,
    /// The merged document before expansion. Kept so a dump can print
    /// references rather than the secrets behind them.
    source: Value,
    disabled_providers: Vec<DisabledProvider>,
    preferences: Option<Preferences>,
    preference_warnings: Vec<String>,
}

/// A DRM provider left out because a credential it references resolved
/// nowhere. Tracks on its domains play without its key requests.
#[derive(Clone, Debug, derive_more::Display)]
#[display("DRM provider `{name}` is off: {missing}")]
pub struct DisabledProvider {
    name: String,
    missing: MissingEnv,
}

/// Why a document could not be turned into a configuration.
#[derive(Debug, derive_more::Display, derive_more::Error)]
#[error(ignore)]
#[non_exhaustive]
pub enum LoadError {
    /// A path the operator named does not exist.
    #[display("configuration file not found: {}", _0.display())]
    Missing(PathBuf),
    /// A document could not be read from disk.
    #[display("cannot read {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[error(source)]
        source: io::Error,
    },
    /// A document's text is not YAML.
    #[display("cannot parse {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        #[error(source)]
        source: serde_yaml_ng::Error,
    },
    /// A document does not match the schema -- either the merged tree, or an
    /// overlay whose root is not a mapping, refused before any merge.
    #[display("cannot parse {resource}: {detail}")]
    Schema { resource: String, detail: String },
    /// A reference the document names resolved nowhere.
    #[display("{_0}")]
    Env(#[error(source)] MissingEnv),
}

impl Config {
    /// Knobs the document's `app:` section sets on the built [`AppConfig`].
    ///
    /// [`AppConfig`]: crate::config::AppConfig
    #[must_use]
    pub fn app(&self) -> AppConfigPatch {
        self.document.app.clone()
    }

    /// The media-identity registry the asset store reads.
    #[must_use]
    pub fn asset_layouts(&self) -> AssetLayoutRegistry {
        asset_layouts(&self.document.assets, &self.document.drm)
    }

    /// Knobs the document sets on the asset store. A document that names no
    /// backend resolves to [`StorageBackend::default`] — a stable root under
    /// the system temp directory — and deliberately not to
    /// `AssetStore::open`'s own fallback, which is a fresh unique directory
    /// per launch and would move the on-disk cache every run.
    #[must_use]
    pub fn assets_store(&self) -> AssetStoreConfigPatch {
        let mut store = self.document.assets_store.clone();
        store.backend.get_or_insert_with(StorageBackend::default);
        store
    }

    /// What the document's `beat:` section says about source beat analysis,
    /// merged onto the crate's own defaults. The backend the analyzer resamples
    /// through is the caller's, never a document key.
    ///
    /// # Errors
    /// Returns the [`BeatAnalysisConfigPatchError`] the merged policy was
    /// refused with, naming the section that carried the refused value, rather
    /// than searching a tempo band the detector never scores.
    pub fn beat(
        &self,
    ) -> Result<BeatAnalysisConfig<PlaybackResamplerBackend>, BeatAnalysisConfigPatchError> {
        let mut config = BeatAnalysisConfig::default();
        config.apply(self.document.beat.clone())?;
        Ok(config)
    }

    /// Knobs the document sets on this session's live broadcast. Applied at
    /// the construction site in `main`, where the worker and pools a
    /// `BroadcastConfig` is built from exist.
    #[cfg(feature = "broadcast")]
    #[must_use]
    pub fn broadcast(&self) -> BroadcastConfigPatch {
        self.document.broadcast.clone()
    }

    /// The DRM providers left out because their credentials resolved nowhere.
    #[must_use]
    pub fn disabled_providers(&self) -> &[DisabledProvider] {
        &self.disabled_providers
    }

    /// Knobs the document sets on the background dispatchers the app builds.
    /// Applied at each construction site, which keeps its own thread name.
    #[must_use]
    pub fn dispatcher(&self) -> DispatcherConfigPatch {
        self.document.dispatcher.clone()
    }

    /// Knobs the document sets on the shared downloader, the ABR controller
    /// it owns among them: `abr_settings` is a nested patch, so
    /// `downloader.abr_settings` is the document's only spelling for
    /// `kithara-abr`'s configuration. Applied at the construction site in
    /// `main`, where the HTTP client the downloader is built around exists.
    #[must_use]
    pub fn downloader(&self) -> DownloaderConfigPatch {
        self.document.downloader.clone()
    }

    /// The DRM policy the key registry resolves through, with each plugin
    /// grant added to the key requests of the provider its domain holds.
    ///
    /// # Errors
    /// Returns [`PolicyError`] when a provider declares a policy that cannot
    /// be honoured.
    pub fn drm_policy(&self, grants: &[KeyAccess]) -> Result<DomainKeyPolicy, PolicyError> {
        drm_policy(&self.document.drm, grants)
    }

    /// The effective configuration as a document. Printed before expansion, so
    /// a dump names `$KITHARA_...` rather than handing out the secret behind it.
    #[must_use]
    pub fn dump(&self) -> String {
        serde_yaml_ng::to_string(&self.source)
            .unwrap_or_else(|e| format!("cannot render the configuration: {e}"))
    }

    /// Knobs the document sets on every file track's stream.
    #[must_use]
    pub fn file(&self) -> FileConfigPatch {
        self.document.file.clone()
    }

    /// Knobs the document sets on the asset store's flush policy.
    #[must_use]
    pub fn flush(&self) -> FlushPolicyPatch {
        self.document.flush.clone()
    }

    /// Knobs the document sets on every HLS track's stream.
    #[must_use]
    pub fn hls(&self) -> HlsConfigPatch {
        self.document.hls.clone()
    }

    /// The HTTP options the document names.
    #[must_use]
    pub fn net(&self) -> NetOptionsPatch {
        self.document.net.clone()
    }

    /// The overlay this configuration was read with, or the place one is
    /// looked for when none was found.
    #[must_use]
    pub fn overlay(&self) -> Option<&Path> {
        self.overlay.as_deref()
    }

    /// Knobs the document sets on the one playback worker every deck
    /// shares. Applied at the construction site in `main`, where the pools it
    /// is built from exist.
    #[must_use]
    pub fn play_worker(&self) -> PlayWorkerConfigPatch {
        self.document.play_worker.clone()
    }

    /// Knobs the document sets on the application's buffer pools.
    #[must_use]
    pub fn pools(&self) -> PoolsSection {
        self.document.pools.clone()
    }

    /// Startup preference diagnostics, retained until the caller can log them.
    #[must_use]
    pub fn preference_warnings(&self) -> &[String] {
        &self.preference_warnings
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn preferences(&self) -> Option<Preferences> {
        self.preferences.clone()
    }

    /// The preferences file on platforms with a file store.
    #[must_use]
    pub fn preferences_path(&self) -> Option<&Path> {
        self.preferences.as_ref().map(Preferences::path)
    }

    /// Knobs the document sets on the queue.
    #[must_use]
    pub fn queue(&self) -> QueueConfigPatch {
        self.document.queue.clone()
    }

    /// Each library source's entry by source id, references resolved; the
    /// source that reads an entry owns its schema.
    #[must_use]
    pub const fn sources(&self) -> &BTreeMap<String, Value> {
        &self.document.sources
    }

    /// Tracks the document opens with.
    #[must_use]
    pub fn tracks(&self) -> &[String] {
        &self.document.playlist.tracks
    }

    /// Builds UI settings from crate defaults and the document's `ui:` section.
    /// The `draw_pool:` limits are applied before `DrawBuffers::try_new` constructs
    /// `draw_buffers`; the binary and tests use this same composition.
    ///
    /// # Errors
    /// Returns [`PoolError`] when the document's draw-pool limits fail the generated
    /// schema, without aborting on document-provided values.
    #[cfg(feature = "gui")]
    pub fn ui(&self) -> Result<UiConfig, PoolError> {
        let mut draw_pool = DrawPoolLimits::default();
        draw_pool.apply(self.document.draw_pool.clone());
        let mut config = UiConfig::builder()
            .draw_buffers(DrawBuffers::try_new(draw_pool)?)
            .build();
        config.apply(self.document.ui.clone());
        Ok(config)
    }

    #[must_use]
    pub fn warp(&self) -> WarpConfigPatch {
        self.document.warp.clone()
    }

    /// Knobs the document sets on the compute worker.
    #[must_use]
    pub fn worker(&self) -> WorkerConfigPatch {
        self.document.worker.clone()
    }

    delegate::delegate! {
        to self.document.audio {
            /// Knobs the document sets on every track's audio pipeline. `audio:`,
            /// `hls:`, and `file:` are the document's only spelling for the three
            /// configurations a track is opened with -- `resource.audio`,
            /// `resource.hls`, and `resource.file` are refused -- and each rides to
            /// its construction site as a patch, because none of those configurations
            /// exists until a track does.
            #[must_use]
            #[field(pipeline)]
            #[expr($.clone())]
            pub fn audio(&self) -> AudioConfigPatch;
            #[must_use]
            #[field]
            pub fn preload_chunks(&self) -> Option<NonZeroUsize>;
            #[must_use]
            #[field]
            pub fn audio_buffer_chunks(&self) -> Option<NonZeroUsize>;
        }
    }
}

impl Config {
    fn decode(
        source: &Value,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(Document, Vec<DisabledProvider>), LoadError> {
        let mut expanded = source.clone();
        let mut providers =
            Self::providers_mut(&mut expanded).map_or_else(Default::default, mem::take);
        expand(&mut expanded, "", lookup).map_err(LoadError::Env)?;
        let disabled = Self::expand_providers(&mut providers, lookup);
        if let Some(slot) = Self::providers_mut(&mut expanded) {
            *slot = providers;
        }
        let document = serde_yaml_ng::from_value(expanded).map_err(|_| LoadError::Schema {
            resource: "configuration document".to_string(),
            detail: schema_detail(source),
        })?;
        Ok((document, disabled))
    }

    /// Expands each DRM provider on its own. A provider is credentials for one
    /// key server, so one whose references resolve nowhere is left out rather
    /// than stopping a build that has none of them; every other reference in
    /// the document stays required.
    fn expand_providers(
        providers: &mut Vec<Value>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<DisabledProvider> {
        let mut disabled: Vec<DisabledProvider> = Vec::new();
        let mut index = 0;
        providers.retain_mut(|provider| {
            let path = format!("drm.providers[{index}]");
            index += 1;
            match expand(provider, &path, lookup) {
                Ok(()) => true,
                Err(missing) => {
                    let name = provider
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(&path);
                    disabled.push(DisabledProvider {
                        name: name.to_string(),
                        missing,
                    });
                    false
                }
            }
        });
        disabled
    }

    /// Read the configuration: the baked document, an overlay laid on top, then
    /// environment references expanded over the result.
    ///
    /// `explicit` is a path the operator named and must exist; `beside` is the
    /// conventional file next to the executable and may be absent.
    ///
    /// # Errors
    /// Returns [`LoadError`] when a named file is missing or unreadable, a
    /// document does not match the schema, or a reference resolves nowhere.
    pub fn load(explicit: Option<&Path>, beside: Option<&Path>) -> Result<Self, LoadError> {
        Self::load_with_preferences(
            explicit,
            beside,
            Preferences::default_path().as_deref(),
            &secret,
        )
    }

    /// Loads desktop preferences from an explicit path instead of the system path.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::load`].
    #[cfg(test)]
    pub(crate) fn load_at(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        preferences: &Path,
    ) -> Result<Self, LoadError> {
        Self::load_with_preferences(explicit, beside, Some(preferences), &secret)
    }

    /// An explicit `null` for a named key blanks that key, but an empty file at the root is treated
    /// as one left to fill in later rather than an override that wipes the document.
    #[cfg(test)]
    fn load_with(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, LoadError> {
        Self::load_with_preferences(explicit, beside, None, lookup)
    }

    pub(super) fn load_with_preferences(
        explicit: Option<&Path>,
        beside: Option<&Path>,
        preferences_path: Option<&Path>,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, LoadError> {
        let mut source: Value =
            serde_yaml_ng::from_str(BAKED_DOCUMENT).map_err(|source| LoadError::Parse {
                source,
                path: PathBuf::from(consts::BAKED_PATH),
            })?;

        let overlay_path = Self::overlay_path(explicit, beside)?;
        if let Some(path) = overlay_path.as_deref() {
            match Self::read(path)? {
                Value::Null => {}
                Value::Mapping(mut over) => {
                    over.remove(Secrets::SECTION);
                    merge(&mut source, Value::Mapping(over));
                }
                _ => {
                    return Err(LoadError::Schema {
                        resource: path.display().to_string(),
                        detail: "the root of a configuration document must be a mapping"
                            .to_string(),
                    });
                }
            }
        }

        let preferences_path = if cfg!(target_arch = "wasm32") {
            None
        } else {
            preferences_path
        };
        let (preferences, preference_warnings) = match preferences_path {
            Some(path) => {
                let (preferences, warnings) =
                    Preferences::read(path.to_path_buf(), source.clone(), lookup)?;
                (Some(preferences), warnings)
            }
            None => (None, Vec::new()),
        };
        if let Some(preferences) = &preferences {
            merge(&mut source, preferences.patch().clone());
        }
        let (document, disabled_providers) = Self::decode(&source, lookup)?;
        let overlay = overlay_path.or_else(|| beside.map(Path::to_path_buf));
        Ok(Self {
            document,
            overlay,
            source,
            disabled_providers,
            preferences,
            preference_warnings,
        })
    }

    fn overlay_path(
        explicit: Option<&Path>,
        beside: Option<&Path>,
    ) -> Result<Option<PathBuf>, LoadError> {
        if let Some(path) = explicit {
            return if path.exists() {
                Ok(Some(path.to_path_buf()))
            } else {
                Err(LoadError::Missing(path.to_path_buf()))
            };
        }
        Ok(beside.filter(|path| path.exists()).map(Path::to_path_buf))
    }

    fn providers_mut(tree: &mut Value) -> Option<&mut Vec<Value>> {
        match tree.get_mut("drm")?.get_mut("providers")? {
            Value::Sequence(providers) => Some(providers),
            _ => None,
        }
    }

    fn read(path: &Path) -> Result<Value, LoadError> {
        let text = fs::read_to_string(path).map_err(|source| LoadError::Read {
            source,
            path: path.to_path_buf(),
        })?;
        serde_yaml_ng::from_str(&text).map_err(|source| LoadError::Parse {
            source,
            path: path.to_path_buf(),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn validate_preferences(
        base: &Value,
        patch: &Value,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(), LoadError> {
        let mut candidate = base.clone();
        merge(&mut candidate, patch.clone());
        Self::decode(&candidate, lookup).map(|_| ())
    }
}

/// The message for a schema failure, taken from the pre-expansion tree: the
/// offending position still names its `$KITHARA_...` reference there, which is
/// both what the operator has to fix and safe to log. A failure the expanded
/// tree alone has is reported without the value that caused it.
///
/// This is an error-*reporting* rule, not a state-resolution fallback chain:
/// the loader's value path stays single and unchanged -- `document` above is
/// always built from `expanded`. This second, throwaway deserialization only
/// runs on the error path, to find a safe-to-log message.
fn schema_detail(source: &Value) -> String {
    serde_yaml_ng::from_value::<Document>(source.clone()).map_or_else(
        |error| error.to_string(),
        |_| "a resolved environment value does not match the schema".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::{NonZeroU32, NonZeroUsize},
        path::PathBuf,
    };

    use kithara::{
        assets::FlushPolicy,
        hls::SizeProbeMethod,
        host::{HostConfig, HostSettings},
        net::{Compression, NetOptions},
        platform::{
            CancelToken,
            time::Duration,
            tokio::{runtime::Handle, sync::watch},
        },
        ui::{error::UiDocError, ids::SourceUri},
        worker::ComputePool,
    };
    use kithara_app_library::{AccessToken, KeyAccess, Registration, SourcePage};
    use kithara_config::Config as _;
    use serde_yaml_ng::Value;
    use tempfile::TempDir;
    use url::Url;

    use super::{Config, LoadError, StorageBackend, consts::BAKED_PATH};
    use crate::{
        config::AppConfig,
        plugins, pools,
        theme::{Palette, Rgb},
    };

    fn tempdir() -> TempDir {
        tempfile::tempdir().expect("a temporary directory")
    }

    fn write(dir: &TempDir, name: &str, contents: &str) -> PathBuf {
        let path = dir.path().join(format!("{name}.yaml"));
        fs::write(&path, contents).expect("write the test document");
        path
    }

    /// Answers exactly the references the baked document names, so success-path
    /// tests do not depend on the ambient process environment.
    fn env(name: &str) -> Option<String> {
        match name {
            "KITHARA_DRM_PROD_KEY"
            | "KITHARA_DRM_PROD_SP_ZV_TOKEN"
            | "KITHARA_DRM_STAGE_KEY"
            | "KITHARA_DRM_STAGE_AUTH_TOKEN" => Some("test-value".to_string()),
            _ => None,
        }
    }

    #[kithara::test(native)]
    fn no_file_leaves_the_baked_document_in_force() {
        let config = Config::load_with(None, None, &env).expect("the baked document stands alone");

        assert_eq!(
            config.hls().size_probe_method,
            Some(SizeProbeMethod::RangeGet),
            "the shipped document selects range_get"
        );
        assert!(!config.tracks().is_empty());

        let crossfade = config
            .queue()
            .settings
            .crossfade
            .duration
            .expect("the shipped document names a crossfade");
        assert!(
            matches!(crossfade, kithara::play::CrossfadeLength::Seconds(s) if (s - 5.0).abs() < f32::EPSILON),
            "the shipped document pins the 5-second crossfade against the crate default of 1.0"
        );
    }

    #[kithara::test(native)]
    fn a_bars_overlay_keeps_its_authored_unit_when_loaded_and_dumped() {
        let dir = tempdir();
        let path = write(
            &dir,
            "crossfade-bars",
            "queue:\n  settings:\n    crossfade:\n      duration: { unit: bars, value: 4 }\n",
        );
        let config = Config::load_with(Some(&path), None, &env).expect("the bars overlay loads");
        assert!(matches!(
            config.queue().settings.crossfade.duration,
            Some(kithara::play::CrossfadeLength::Bars(bars)) if bars.get() == 4
        ));
        let dumped: super::Document =
            serde_yaml_ng::from_str(&config.dump()).expect("the dumped document parses");
        assert!(matches!(
            dumped.queue.settings.crossfade.duration,
            Some(kithara::play::CrossfadeLength::Bars(bars)) if bars.get() == 4
        ));
    }

    #[kithara::test(native)]
    fn the_browser_overlay_leaves_no_provider_and_four_streams() {
        let overlay = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/app.web.yaml"));

        let config = Config::load_with(Some(&overlay), None, &|_| None)
            .expect("the browser document resolves no reference");
        let source: Value =
            serde_yaml_ng::from_str(&fs::read_to_string(&overlay).expect("read browser document"))
                .expect("parse browser document as untyped YAML");
        let expected_tracks: Vec<String> =
            serde_yaml_ng::from_value(source["playlist"]["tracks"].clone())
                .expect("browser document declares track URLs");

        assert!(config.document.drm.providers.is_empty());
        assert_eq!(expected_tracks.len(), 4);
        assert_eq!(config.tracks(), expected_tracks.as_slice());
        let store = config.assets_store();
        assert_eq!(store.backend, Some(StorageBackend::Memory));
        assert_eq!(store.cache_capacity.map(NonZeroUsize::get), Some(128));
        assert_eq!(store.max_bytes, Some(128 * 1024 * 1024));
    }

    #[kithara::test(native)]
    fn the_configuration_names_the_overlay_it_read_or_the_place_it_looked() {
        let dir = tempdir();
        let named = write(&dir, "named", "hls:\n  size_probe_method: head\n");
        let absent = dir.path().join("kithara.yaml");

        let read = Config::load_with(Some(&named), Some(&absent), &env).expect("the overlay loads");
        let looked =
            Config::load_with(None, Some(&absent), &env).expect("the baked document loads");

        assert_eq!(read.overlay(), Some(named.as_path()));
        assert_eq!(looked.overlay(), Some(absent.as_path()));
    }

    #[kithara::test(native)]
    fn a_file_overrides_only_what_it_names() {
        let dir = tempdir();
        let path = write(
            &dir,
            "overrides-one-field",
            "hls:\n  size_probe_method: head\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(config.hls().size_probe_method, Some(SizeProbeMethod::Head));
        assert!(
            !config.tracks().is_empty(),
            "a section the overlay never names keeps its baked value"
        );
    }

    /// `network` moved `compression` to `net`: the overlay's value must reach
    /// the options the application builds, not the crate's own
    /// `NetOptions::compression` default (`Compression::all()`). `ZSTD` alone
    /// is a value that default cannot produce, so a regression that silently
    /// falls back to the crate default is caught rather than matched by
    /// coincidence.
    #[kithara::test(native)]
    fn the_net_section_compression_reaches_the_options_the_app_builds() {
        let dir = tempdir();
        let path = write(
            &dir,
            "net-compression-only",
            "net:\n  compression: [zstd]\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        let mut net = NetOptions::builder().build();
        net.apply(config.net());

        assert_eq!(
            net.values().compression,
            Compression::ZSTD,
            "the document's `net.compression` reaches the options the app builds"
        );
    }

    /// The worker's two keys survive the load pipeline and stay distinct:
    /// `max_compute_tasks` and `pool` reach the application in one patch.
    /// `WorkerConfig`'s own fields are `pub(crate)`, so the application can
    /// only see what the accessor hands it — that the patch then writes the
    /// ceiling and converts the pool is pinned inside `kithara-worker` by
    /// `a_patch_writes_only_the_field_it_names` and
    /// `a_pool_section_carries_the_documents_thread_count_and_name`.
    #[kithara::test(native)]
    fn the_worker_keys_survive_the_load_pipeline() {
        let dir = tempdir();
        let path = write(
            &dir,
            "worker-and-pool",
            "worker:\n  max_compute_tasks: 4\n  pool:\n    mode: disabled\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let worker = config.worker();

        assert_eq!(worker.max_compute_tasks.map(NonZeroUsize::get), Some(4));
        assert!(
            matches!(worker.pool, Some(ComputePool::Disabled {})),
            "the accessor hands the application the mode the document named"
        );
    }

    /// A document's `queue` key reaches the accessor unchanged, and a knob it
    /// never names stays absent so the crate default that built `QueueConfig`
    /// stands.
    #[kithara::test(native)]
    fn the_queue_section_survives_the_load_pipeline() {
        let dir = tempdir();
        let path = write(
            &dir,
            "queue",
            "queue:\n  max_concurrent_loads: 5\n  mixer:\n    slots: 5\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(config.queue().mixer.slots.map(NonZeroUsize::get), Some(5));
        assert_eq!(
            config.queue().max_concurrent_loads.map(NonZeroUsize::get),
            Some(5)
        );
        assert!(
            config.queue().max_history_size.is_none(),
            "a knob the document does not name reaches the app empty"
        );
    }

    /// The downloader's own keys and the ABR controller nested under them both
    /// survive the load pipeline. `DownloaderConfig`'s fields are `pub(crate)`,
    /// so the application only sees what the accessor hands it — that the patch
    /// then writes through, nested settings included, is pinned inside
    /// `kithara-stream` by `a_patch_writes_only_the_concurrency_it_names` and
    /// `a_nested_abr_patch_reaches_the_downloader`.
    #[kithara::test(native)]
    fn the_downloader_section_carries_its_nested_abr_settings() {
        let dir = tempdir();
        let path = write(
            &dir,
            "downloader-and-abr",
            "downloader:\n  max_concurrent: 8\n  abr_settings:\n    min_switch_interval: 45s\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let downloader = config.downloader();

        assert_eq!(downloader.max_concurrent, Some(8));
        assert_eq!(
            downloader.abr_settings.min_switch_interval,
            Some(Duration::from_secs(45)),
            "`downloader.abr_settings` is the document's only spelling for the ABR controller"
        );
        assert!(
            downloader.soft_timeout.is_none(),
            "a knob the document does not name reaches the app empty"
        );
    }

    /// A document's `flush` key reaches the policy the asset store's hub is
    /// built with, and a knob it never names keeps the crate default.
    #[kithara::test(native)]
    fn the_flush_section_reaches_the_policy_the_app_builds() {
        let dir = tempdir();
        let path = write(&dir, "flush", "flush:\n  debounce: 250ms\n");

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        let mut policy = FlushPolicy::default();
        policy.apply(config.flush());

        assert_eq!(policy.debounce, Duration::from_millis(250));
        assert_eq!(
            policy.force_every_n_ops,
            FlushPolicy::default().force_every_n_ops,
            "a knob the document does not name keeps the crate default"
        );
    }

    /// The three sections a track is opened with each carry their own patch,
    /// and the baked `hls.size_probe_method` an overlay never names survives
    /// alongside them.
    #[kithara::test(native)]
    fn the_audio_hls_and_file_sections_each_reach_their_own_patch() {
        let dir = tempdir();
        let path = write(
            &dir,
            "audio-and-file",
            "audio:\n  preload_chunks: 7\nfile:\n  reader_event_capacity: 512\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(config.preload_chunks(), NonZeroUsize::new(7));
        assert_eq!(config.file().reader_event_capacity, Some(512));
        assert_eq!(
            config.hls().size_probe_method,
            Some(SizeProbeMethod::RangeGet),
            "a section the overlay never names keeps its baked value"
        );
    }

    /// Both sections must compose one built `UiConfig`. This default-based fixture
    /// pins composition; only a separately seeded owner test can distinguish a
    /// whole-struct reset from retention of a pre-existing unnamed value.
    #[cfg(feature = "gui")]
    #[kithara::test(native)]
    fn the_ui_and_draw_pool_sections_compose_one_ui_config() {
        let dir = tempdir();
        let path = write(
            &dir,
            "ui-and-draw-pool",
            "ui:\n  max_arena_bytes: 131072\ndraw_pool:\n  max_buffers: 4\n  command_capacity: 7\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let ui = config
            .ui()
            .unwrap_or_else(|error| panic!("the document's draw-pool limits must build: {error}"));

        assert_eq!(ui.max_arena_bytes, 131_072);
        assert_eq!(ui.draw_buffers.limits().max_buffers, 4);
        assert_eq!(ui.draw_buffers.limits().command_capacity, 7);
        assert_eq!(
            ui.draw_buffers.limits().path_capacity,
            128,
            "a default-vs-default check: the document never names path_capacity, and \
             DrawPoolLimits::default already produces 128, so this does not tell a merge \
             apart from a reset"
        );
    }

    /// The document's `beat:` section reaches the analyzer configuration the
    /// application hands the analysis service. `22_050` is the crate's own
    /// detector rate, so the overlay names one it cannot produce by accident.
    #[kithara::test(native)]
    fn the_beat_section_reaches_the_analyzer_configuration() {
        let dir = tempdir();
        let path = write(&dir, "beat-target-rate", "beat:\n  target_rate: 32000\n");

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let beat = config
            .beat()
            .unwrap_or_else(|error| panic!("the document's beat section must merge: {error}"));

        assert_eq!(beat.target_rate, 32_000);
        assert_eq!(
            beat.detector_window_seconds, 30,
            "a key the document never names keeps the analyzer's own default"
        );
    }

    /// A tempo band the periodicity comb never scores stops the launch under
    /// the key that carried it rather than being clamped into something the
    /// detector can search.
    #[cfg(feature = "beat-dsp")]
    #[kithara::test(native)]
    fn a_beat_section_the_detector_refuses_names_the_key_that_carried_it() {
        let dir = tempdir();
        let path = write(
            &dir,
            "beat-unscored-band",
            "beat:\n  tempo:\n    low: 30.0\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        let error = config
            .beat()
            .expect_err("a band past the scored hypotheses must not reach the detector");

        assert!(
            format!("{error}").starts_with("tempo: "),
            "the refusal names the section that carried it, read as {error}"
        );
    }

    #[kithara::test(native)]
    fn the_pools_section_survives_the_load_pipeline() {
        let dir = tempdir();
        let path = write(
            &dir,
            "pools",
            "pools:\n  budget_bytes: 1048576\n  bytes:\n    max_buffers: 64\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let section = config.pools();

        assert_eq!(section.budget_bytes, Some(1_048_576));
        assert_eq!(section.bytes.max_buffers, Some(64));
        assert!(
            section.samples.max_buffers.is_none(),
            "a pool the document does not name reaches the builder empty"
        );
    }

    #[kithara::test(native)]
    fn the_assets_store_section_survives_the_load_pipeline() {
        let dir = tempdir();
        let path = write(
            &dir,
            "assets-store",
            "assets_store:\n  cache_capacity: 32\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let settings = config.assets_store();

        assert_eq!(settings.cache_capacity.map(NonZeroUsize::get), Some(32));
        assert!(
            settings.max_bytes.is_none(),
            "a knob the document does not name reaches the app empty"
        );
    }

    #[kithara::test(native)]
    fn a_silent_document_leaves_the_store_on_the_stable_default_root() {
        let dir = tempdir();
        let path = write(&dir, "silent-store", "assets_store:\n  max_assets: 8\n");

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(
            config.assets_store().backend,
            Some(StorageBackend::default()),
            "an unnamed backend must resolve to the stable default root, not \
             to the fresh per-launch temp directory `AssetStore::open` falls \
             back to on its own"
        );
    }

    #[kithara::test(native)]
    fn a_document_that_names_a_backend_gets_that_one() {
        let dir = tempdir();
        let path = write(
            &dir,
            "named-store",
            "assets_store:\n  backend:\n    kind: memory\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(config.assets_store().backend, Some(StorageBackend::Memory));
    }

    /// The Host owns the output rate -- it refuses a player whose rate
    /// disagrees, and `Deck::build` reads every player's rate back off the
    /// Host's settings -- so `PlayerConfig::sample_rate` carries
    /// `#[patch(skip)]` and the document names the rate once. It names it
    /// under `app`, not `host`: `HostConfig` is a session-mode enum with no
    /// patch of its own, so `main` reads the key off the built `AppConfig` and
    /// hands it to the Host builder. Seeded off the Host's own default (44100)
    /// so the assertion cannot pass on a key that never arrived.
    #[kithara::test(native)]
    fn a_document_names_the_output_rate_on_the_app_section() {
        let dir = tempdir();
        let path = write(&dir, "output-rate", "app:\n  sample_rate: 48000\n");

        let document = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let pools = pools::build(&document.pools()).expect("valid app pool policy");
        let host = HostConfig::builder(pools)
            .settings(
                HostSettings::builder()
                    .maybe_sample_rate(document.app().sample_rate)
                    .build(),
            )
            .build();

        assert_eq!(host.settings().sample_rate().get(), 48_000);
    }

    fn assembled(
        dir: &TempDir,
        name: &str,
        app: &str,
        grants: &[KeyAccess],
        shutdown: &CancelToken,
    ) -> AppConfig {
        let path = write(
            dir,
            name,
            &format!("assets_store:\n  backend:\n    kind: memory\n{app}"),
        );
        let document = Config::load_with(Some(&path), None, &env).expect("the overlay loads");
        let pools = pools::build(&document.pools()).expect("valid app pool policy");
        let net = AppConfig::client(&document, &pools, shutdown, false);
        AppConfig::assemble()
            .document(&document)
            .pools(pools)
            .net(net)
            .grants(grants)
            .shutdown(shutdown.child())
            .runtime(Handle::current())
            .ui_package(PathBuf::from("/shipped/ui"))
            .call()
            .expect("the document assembles")
    }

    #[kithara::test(native, tokio)]
    async fn the_app_section_lands_on_the_assembled_configuration() {
        let dir = tempdir();
        let shutdown = CancelToken::root();

        let named = assembled(
            &dir,
            "named",
            concat!(
                "app:\n  ui_package: /document/ui\n  sample_rate: 48000\n",
                "  palette:\n    accent: [10, 20, 30]\n",
            ),
            &[],
            &shutdown,
        );
        assert_eq!(named.ui_package, Some(PathBuf::from("/document/ui")));
        assert_eq!(named.palette.accent, Rgb(10, 20, 30));
        assert_eq!(named.palette.bg, Palette::default().bg);
        assert_eq!(named.sample_rate, NonZeroU32::new(48_000));

        let silent = assembled(&dir, "silent", "", &[], &shutdown);
        assert_eq!(silent.ui_package, Some(PathBuf::from("/shipped/ui")));
        assert_eq!(silent.palette.accent, Palette::default().accent);
        assert_eq!(silent.sample_rate, None);

        shutdown.cancel();
    }

    /// A registered plugin's grant reaches the key requests of its provider.
    #[kithara::test(native, tokio)]
    async fn a_plugin_grant_reaches_the_assembled_key_requests() {
        let dir = tempdir();
        let shutdown = CancelToken::root();
        let (_sender, token) = watch::channel(Some(AccessToken::new("synthetic-token".to_owned())));
        let page = SourcePage {
            id: "probe",
            endpoints: Vec::new(),
            texts: Vec::new(),
        };
        let registered = Registration::new(page, |_| {
            Err(UiDocError::NotFound {
                origin: SourceUri("probe".to_owned()),
                rel: String::new(),
            })
        })
        .key_access(KeyAccess::new("example.com", "X-Auth-Token", token));

        let config = assembled(
            &dir,
            "granted",
            concat!(
                "drm:\n  providers:\n    - name: example\n",
                "      domains: [example.com]\n      cipher_key: secret\n",
            ),
            &plugins::grants(&[registered]),
            &shutdown,
        );

        let key = config
            .drm
            .registry()
            .prepare(&Url::parse("https://example.com/key.bin").expect("valid url"))
            .expect("the provider serves the key host");
        assert_eq!(
            key.headers.get("X-Auth-Token").map(String::as_str),
            Some("synthetic-token")
        );
        shutdown.cancel();
    }

    /// The proof the section is gone rather than merely unread: `network` no
    /// longer exists on `Document` at all (`size_probe_method` moved to `hls`,
    /// `compression` moved to `net` earlier), so naming `network` at the top
    /// level is refused by `deny_unknown_fields` through the whole
    /// merge-expand-type pipeline instead of silently parsing and being
    /// ignored.
    #[kithara::test(native)]
    fn a_network_section_is_rejected() {
        let dir = tempdir();
        let path = write(
            &dir,
            "stale-section",
            "network:\n  size_probe_method: head\n",
        );

        let error =
            Config::load_with(Some(&path), None, &env).expect_err("network was renamed to hls");

        let report = error.to_string();
        assert!(matches!(error, LoadError::Schema { .. }), "{report}");
        assert!(report.contains("network"), "{report}");
    }

    #[kithara::test(native)]
    fn an_empty_overlay_leaves_the_baked_document_in_force() {
        let dir = tempdir();
        let path = write(&dir, "empty", "");

        let config = Config::load_with(Some(&path), None, &env).expect("an empty overlay loads");

        assert_eq!(
            config.hls().size_probe_method,
            Some(SizeProbeMethod::RangeGet)
        );
        assert!(
            !config.tracks().is_empty(),
            "a file with nothing in it overrides nothing"
        );
    }

    #[kithara::test(native)]
    fn an_overlay_of_comments_alone_leaves_the_baked_document_in_force() {
        let dir = tempdir();
        let path = write(&dir, "comments", "# fill this in later\n");

        let config = Config::load_with(Some(&path), None, &env).expect("an empty overlay loads");

        assert!(!config.tracks().is_empty());
    }

    #[kithara::test(native)]
    fn an_overlay_whose_root_is_a_sequence_names_that_file() {
        let dir = tempdir();
        let path = write(&dir, "sequence-root", "- a\n- b\n");

        let error =
            Config::load_with(Some(&path), None, &env).expect_err("a document root is a mapping");

        let report = error.to_string();
        assert!(matches!(error, LoadError::Schema { .. }), "{report}");
        assert!(report.contains("sequence-root.yaml"), "{report}");
        assert!(
            !report.contains(BAKED_PATH),
            "one file is at fault, not the merge: {report}"
        );
    }

    #[kithara::test(native)]
    fn a_path_named_explicitly_must_exist() {
        let dir = tempdir();
        let missing = dir.path().join("absent.yaml");

        let error = Config::load(Some(&missing), None).expect_err("the operator named this file");

        assert!(matches!(error, LoadError::Missing(_)));
    }

    #[kithara::test(native)]
    fn a_file_beside_the_binary_may_be_absent() {
        let dir = tempdir();
        let absent = dir.path().join("not-there.yaml");

        Config::load_with(None, Some(&absent), &env).expect("an unnamed file is optional");
    }

    #[kithara::test(native)]
    fn an_unresolved_reference_refuses_to_start() {
        let dir = tempdir();
        let path = write(
            &dir,
            "unresolved-reference",
            "hls:\n  size_probe_method: $KITHARA_DEFINITELY_UNSET_IN_TESTS\n",
        );

        let error = Config::load(Some(&path), None).expect_err("the reference resolves nowhere");

        assert!(
            error
                .to_string()
                .contains("KITHARA_DEFINITELY_UNSET_IN_TESTS"),
            "{error}"
        );
    }

    #[kithara::test(native)]
    fn the_baked_document_starts_without_credentials() {
        let config = Config::load_with(None, None, &|_| None)
            .expect("a build without DRM credentials still starts");

        assert!(
            config.document.drm.providers.is_empty(),
            "no provider runs without its credentials"
        );
        let report: Vec<String> = config
            .disabled_providers()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(report.len(), 2, "{report:?}");
        assert!(report[0].contains("zvuk-prod"), "{report:?}");
        assert!(report[0].contains("KITHARA_DRM_PROD_KEY"), "{report:?}");
        assert!(report[1].contains("zvuk-stage"), "{report:?}");
    }

    #[kithara::test(native)]
    fn a_provider_without_its_credentials_is_left_out_and_named() {
        let dir = tempdir();
        let path = write(
            &dir,
            "partial-credentials",
            concat!(
                "drm:\n  providers:\n",
                "    - name: open\n      domains: [open.test]\n      cipher_key: literal\n",
                "    - name: locked\n      domains: [locked.test]\n",
                "      cipher_key: $KITHARA_DEFINITELY_UNSET_IN_TESTS\n",
            ),
        );

        let config = Config::load_with(Some(&path), None, &|_| None)
            .expect("a provider without credentials does not stop startup");

        let kept: Vec<&str> = config
            .document
            .drm
            .providers
            .iter()
            .map(|provider| provider.name.as_str())
            .collect();
        assert_eq!(kept, ["open"]);
        let [disabled] = config.disabled_providers() else {
            panic!("exactly one provider is off");
        };
        let report = disabled.to_string();
        assert!(report.contains("locked"), "{report}");
        assert!(
            report.contains("KITHARA_DEFINITELY_UNSET_IN_TESTS (drm.providers[1].cipher_key)"),
            "{report}"
        );
    }

    #[kithara::test(native)]
    fn a_malformed_file_names_its_path() {
        let dir = tempdir();
        let path = write(&dir, "malformed", "hls: [not, a, mapping]\n");

        let error = Config::load_with(Some(&path), None, &env).expect_err("the shape is wrong");

        let report = error.to_string();
        assert!(report.contains("malformed.yaml"), "{report}");
        assert!(report.contains("<baked app.yaml>"), "{report}");
    }

    #[kithara::test(native)]
    fn a_reference_in_a_typed_field_reports_the_reference_not_its_value() {
        let dir = tempdir();
        let path = write(
            &dir,
            "typed-field",
            "queue:\n  settings:\n    crossfade:\n      duration: $KITHARA_DRM_PROD_KEY\n",
        );

        let error =
            Config::load_with(Some(&path), None, &env).expect_err("a string is not a float");

        let report = error.to_string();
        assert!(report.contains("$KITHARA_DRM_PROD_KEY"), "{report}");
        assert!(!report.contains("test-value"), "{report}");
    }

    #[kithara::test(native)]
    fn the_dump_carries_references_not_secrets() {
        let config = Config::load_with(None, None, &env).expect("the baked document stands alone");

        let dump = config.dump();

        assert!(
            dump.contains("$KITHARA_DRM_PROD_KEY"),
            "the dump prints the reference, not what it resolves to"
        );
    }

    /// The overlay's `secrets` section belongs to the secret store: it is no
    /// configuration, and neither a dump nor a debug render shows it.
    #[kithara::test(native)]
    fn the_overlay_secrets_section_stays_out_of_the_configuration() {
        let dir = tempdir();
        let path = write(
            &dir,
            "secrets",
            "secrets:\n  zvuk: synthetic-stored-secret\nhls:\n  size_probe_method: head\n",
        );

        let config = Config::load_with(Some(&path), None, &env).expect("the overlay loads");

        assert_eq!(config.hls().size_probe_method, Some(SizeProbeMethod::Head));
        let shown = format!("{}\n{config:?}", config.dump());
        assert!(!shown.contains("synthetic-stored-secret"), "{shown}");
    }

    #[kithara::test(native)]
    fn a_debug_render_carries_references_not_secrets() {
        let config = Config::load_with(None, None, &env).expect("the baked document stands alone");

        let rendered = format!("{config:?}");

        assert!(rendered.contains("$KITHARA_DRM_PROD_KEY"), "{rendered}");
        assert!(!rendered.contains("test-value"), "{rendered}");
    }
}
