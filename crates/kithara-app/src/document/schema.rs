use std::{collections::BTreeMap, num::NonZeroUsize};

#[cfg(feature = "broadcast")]
use kithara::broadcast::BroadcastConfigPatch;
#[cfg(feature = "gui")]
use kithara::ui::source::{DrawPoolLimitsPatch, UiConfigPatch};
use kithara::{
    analysis::BeatAnalysisConfigPatch,
    assets::{AssetStoreConfigPatch, FlushPolicyPatch},
    audio::AudioConfigPatch,
    download::DownloaderConfigPatch,
    file::FileConfigPatch,
    hls::HlsConfigPatch,
    net::NetOptionsPatch,
    play::PlayWorkerConfigPatch,
    queue::QueueConfigPatch,
    warp::WarpConfigPatch,
    worker::{DispatcherConfigPatch, WorkerConfigPatch},
};
use serde::{Deserialize, de::Error};
use serde_yaml_ng::Value;

use crate::{config::AppConfigPatch, pools::PoolsSection};

/// Everything one configuration document can say. Sections default to empty, so
/// a document names only what it changes.
///
/// Deserialize-only on purpose: by the time a document is typed its references
/// are resolved, so this tree holds cipher keys and header secrets in the clear.
/// Rendering the configuration is [`Config::dump`]'s job, and it prints the
/// pre-expansion source instead.
///
/// [`Config::dump`]: crate::document::Config::dump
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Document {
    #[serde(deserialize_with = "deserialize_app")]
    pub(crate) app: AppConfigPatch,
    pub(crate) assets: Assets,
    pub(crate) assets_store: AssetStoreConfigPatch,
    pub(crate) audio: Audio,
    pub(crate) beat: BeatAnalysisConfigPatch,
    #[cfg(feature = "broadcast")]
    pub(crate) broadcast: BroadcastConfigPatch,
    /// Thread budgets the app builds its background dispatchers with. The
    /// thread name is not among them: a dispatcher is named where it is
    /// built.
    pub(crate) dispatcher: DispatcherConfigPatch,
    pub(crate) downloader: DownloaderConfigPatch,
    /// Draw-pool retention limits `UiConfig::draw_buffers` is built from.
    /// Read before `DrawBuffers` is constructed, never patched onto
    /// `UiConfig` afterwards -- see `Config::ui`.
    #[cfg(feature = "gui")]
    pub(crate) draw_pool: DrawPoolLimitsPatch,
    pub(crate) drm: Drm,
    pub(crate) file: FileConfigPatch,
    pub(crate) flush: FlushPolicyPatch,
    pub(crate) hls: HlsConfigPatch,
    pub(crate) net: NetOptionsPatch,
    /// Thread budgets of the one playback worker every deck shares.
    pub(crate) play_worker: PlayWorkerConfigPatch,
    pub(crate) playlist: Playlist,
    pub(crate) pools: PoolsSection,
    pub(crate) queue: QueueConfigPatch,
    /// Library sources by id. Each source reads its own entry; a null or
    /// absent entry mounts no source.
    pub(crate) sources: BTreeMap<String, Value>,
    /// The toolkit's own tunables -- arena bytes and node limits, read by
    /// both hosts, plus `screen_cache`, which only the retained host reads
    /// (see `UiConfig::screen_cache` in `kithara-ui`). `draw_buffers` is not
    /// among them: it carries `UiConfig`'s own `#[patch(skip)]` because it is
    /// a *built* value, and `draw_pool` above is the document's way of naming
    /// what it is built from -- see `Config::ui`.
    #[cfg(feature = "gui")]
    pub(crate) ui: UiConfigPatch,
    pub(crate) worker: WorkerConfigPatch,
    pub(crate) warp: WarpConfigPatch,
}

fn deserialize_app<'de, D>(deserializer: D) -> Result<AppConfigPatch, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let app = AppConfigPatch::deserialize(deserializer)?;
    if let Some(eq_bands) = app.eq_bands
        && !matches!(eq_bands, 3 | 4)
    {
        return Err(Error::custom(format!(
            "app.eq_bands must be 3 or 4, got {eq_bands}"
        )));
    }
    Ok(app)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Audio {
    pub(crate) pipeline: AudioConfigPatch,
    pub(crate) preload_chunks: Option<NonZeroUsize>,
    pub(crate) audio_buffer_chunks: Option<NonZeroUsize>,
}

impl<'de> Deserialize<'de> for Audio {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = BTreeMap::<String, Value>::deserialize(deserializer)?;
        let preload_chunks = fields
            .remove("preload_chunks")
            .map(serde_yaml_ng::from_value)
            .transpose()
            .map_err(Error::custom)?;
        let audio_buffer_chunks = fields
            .remove("audio_buffer_chunks")
            .map(serde_yaml_ng::from_value)
            .transpose()
            .map_err(Error::custom)?;
        let pipeline = serde_yaml_ng::from_value(Value::Mapping(
            fields
                .into_iter()
                .map(|(key, value)| (Value::String(key), value))
                .collect(),
        ))
        .map_err(Error::custom)?;
        Ok(Self {
            pipeline,
            preload_chunks,
            audio_buffer_chunks,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Assets {
    pub(crate) cache_identity: Vec<CacheIdentityRule>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CacheIdentityRule {
    pub(crate) domains: Vec<String>,
    pub(crate) query_parameters: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Playlist {
    pub(crate) tracks: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Drm {
    pub(crate) providers: Vec<DrmProvider>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DrmProvider {
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) seed: SeedSpec,
    /// Cipher key for this provider. A document references a secret through
    /// `$KITHARA_...`; expansion has already run by the time this parses.
    pub(crate) cipher_key: String,
    pub(crate) name: String,
    pub(crate) domains: Vec<String>,
}

/// Shape of the per-request `X-Encrypted-Key` salt.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SeedSpec {
    pub(crate) alphabet: SeedAlphabet,
    pub(crate) length: usize,
}

impl Default for SeedSpec {
    fn default() -> Self {
        Self {
            alphabet: SeedAlphabet::Hex,
            length: 8,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SeedAlphabet {
    #[default]
    Hex,
    Alphanumeric,
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara::{platform::time::Duration, worker::ComputePool};

    use super::Document;
    use crate::baked::BAKED_DOCUMENT;

    #[kithara::test(native)]
    fn the_baked_document_parses_under_the_schema() {
        let document: Document =
            serde_yaml_ng::from_str(BAKED_DOCUMENT).expect("the baked document matches the schema");

        #[cfg(feature = "zvuk")]
        {
            assert!(
                !document.playlist.tracks.is_empty(),
                "the baked document ships a playlist"
            );
            assert!(
                !document.drm.providers.is_empty(),
                "the baked document ships DRM providers"
            );
            assert!(
                !document.assets.cache_identity.is_empty(),
                "the baked document ships cache-identity rules"
            );
        }
        #[cfg(not(feature = "zvuk"))]
        {
            assert!(
                document.playlist.tracks.is_empty(),
                "the public baked document ships an empty playlist"
            );
            assert!(
                document.drm.providers.is_empty(),
                "the public baked document ships no DRM providers"
            );
            assert!(
                document.assets.cache_identity.is_empty(),
                "the public baked document ships no proprietary cache-identity rules"
            );
        }
    }

    #[kithara::test(native)]
    #[case::an_unknown_field_is_refused_and_named(
        "warp:\n  fade_style: dj\n",
        "fade_style",
        "a typo must not pass silently"
    )]
    #[case::the_dispatcher_thread_name_is_not_a_document_key(
        "dispatcher:\n  name: renamed\n",
        "name",
        "one document key must not rename every dispatcher"
    )]
    #[case::a_network_section_is_rejected(
        "network:\n  size_probe_method: head\n",
        "network",
        "network was renamed to hls"
    )]
    #[case::a_playback_section_is_rejected(
        "playback:\n  crossfade_seconds: 5.0\n",
        "playback",
        "playback was folded into player.crossfade_duration"
    )]
    #[case::a_resource_section_is_rejected(
        "resource:\n  preload_chunks: 5\n",
        "resource",
        "resource was split into its own audio, hls, and file sections"
    )]
    fn rejected_document_keys_are_named(
        #[case] yaml: &str,
        #[case] expected: &str,
        #[case] reason: &str,
    ) {
        let error = serde_yaml_ng::from_str::<Document>(yaml).expect_err(reason);

        assert!(error.to_string().contains(expected), "{error}");
    }

    #[kithara::test(native)]
    fn audio_buffers_and_pipeline_settings_share_one_section() {
        let document: Document = serde_yaml_ng::from_str(
            "audio:\n  preload_chunks: 7\n  audio_buffer_chunks: 9\n  decoder: {}\n",
        )
        .expect("buffer and decoder settings parse together");

        assert_eq!(document.audio.preload_chunks, NonZeroUsize::new(7));
        assert_eq!(document.audio.audio_buffer_chunks, NonZeroUsize::new(9));
    }

    #[kithara::test(native)]
    fn a_document_names_the_background_load_cap() {
        let document: Document = serde_yaml_ng::from_str("queue:\n  max_concurrent_loads: 5\n")
            .expect("the background load cap is valid");
        assert_eq!(document.queue.max_concurrent_loads, NonZeroUsize::new(5));
    }

    #[kithara::test(native)]
    fn app_eq_bands_accepts_only_three_or_four() {
        for count in [3_usize, 4] {
            let document: Document =
                serde_yaml_ng::from_str(&format!("app:\n  eq_bands: {count}\n"))
                    .expect("admitted EQ band count parses");
            assert_eq!(document.app.eq_bands, Some(count));
        }

        for count in [0_usize, 2, 5, usize::MAX] {
            let error =
                serde_yaml_ng::from_str::<Document>(&format!("app:\n  eq_bands: {count}\n"))
                    .expect_err("unsupported EQ band count must be rejected");
            assert!(
                error.to_string().contains("app.eq_bands must be 3 or 4"),
                "{error}"
            );
        }
    }

    #[kithara::test(native)]
    fn audio_rejects_unknown_and_zero_buffer_settings() {
        for yaml in [
            "audio:\n  preload_chunk: 7\n",
            "audio:\n  preload_chunks: 0\n",
            "audio:\n  audio_buffer_chunks: 0\n",
        ] {
            assert!(serde_yaml_ng::from_str::<Document>(yaml).is_err(), "{yaml}");
        }
    }

    #[kithara::test(native)]
    fn an_empty_document_is_all_defaults() {
        let document: Document = serde_yaml_ng::from_str("{}").expect("an empty document is valid");

        assert!(
            document.hls.size_probe_method.is_none(),
            "a document naming no hls section leaves the crate default standing"
        );
        assert!(document.playlist.tracks.is_empty());
        assert!(
            document.worker.max_compute_tasks.is_none(),
            "a document naming no worker section leaves the crate default standing"
        );
        assert!(
            document.worker.pool.is_none(),
            "a document naming no compute pool leaves the crate default standing"
        );
        assert!(
            document.pools.budget_bytes.is_none(),
            "a document naming no pools section leaves the region budget standing"
        );
        assert!(
            document.assets_store.cache_capacity.is_none(),
            "a document naming no assets_store section leaves the crate default standing"
        );
        assert!(
            document.queue.mixer.slots.is_none(),
            "a document naming no queue section leaves the crate default standing"
        );
        assert!(
            document.queue.max_concurrent_loads.is_none(),
            "a document naming no queue section leaves the crate default standing"
        );
        assert!(
            document.audio.preload_chunks.is_none(),
            "a document naming no audio section leaves the crate default standing"
        );
        assert!(
            document.file.reader_event_capacity.is_none(),
            "a document naming no file section leaves the crate default standing"
        );
        assert!(
            document.dispatcher.wait_timeout.is_none(),
            "a document naming no dispatcher section leaves the crate default standing"
        );
        assert!(
            document.play_worker.wait_timeout.is_none(),
            "a document naming no play_worker section leaves the crate default standing"
        );
    }

    #[kithara::test(native)]
    fn an_assets_store_section_names_the_cache_capacity() {
        let document: Document = serde_yaml_ng::from_str("assets_store:\n  cache_capacity: 32\n")
            .expect("a valid document");

        assert_eq!(
            document.assets_store.cache_capacity.map(NonZeroUsize::get),
            Some(32)
        );
        assert!(
            document.assets_store.max_bytes.is_none(),
            "naming the cache capacity does not name the byte cap"
        );
    }

    #[kithara::test(native)]
    fn a_pools_section_names_one_pool_without_touching_the_other() {
        let document: Document = serde_yaml_ng::from_str("pools:\n  bytes:\n    max_buffers: 64\n")
            .expect("a valid document");

        assert_eq!(document.pools.bytes.max_buffers, Some(64));
        assert!(
            document.pools.samples.max_buffers.is_none(),
            "naming one pool leaves the other empty"
        );
    }

    #[kithara::test(native)]
    fn a_dispatcher_section_names_the_wait_budget() {
        let document: Document = serde_yaml_ng::from_str("dispatcher:\n  wait_timeout: 4ms\n")
            .expect("a valid document");

        assert_eq!(
            document.dispatcher.wait_timeout,
            Some(Duration::from_millis(4))
        );
    }

    #[kithara::test(native)]
    fn a_play_worker_section_names_the_track_ceiling() {
        let document: Document =
            serde_yaml_ng::from_str("play_worker:\n  capacity: 4\n").expect("a valid document");

        assert_eq!(
            document.play_worker.capacity.map(NonZeroUsize::get),
            Some(4)
        );
    }

    #[kithara::test(native)]
    fn a_worker_section_names_the_compute_task_ceiling() {
        let document: Document =
            serde_yaml_ng::from_str("worker:\n  max_compute_tasks: 4\n").expect("a valid document");

        assert_eq!(
            document.worker.max_compute_tasks.map(NonZeroUsize::get),
            Some(4)
        );
        assert!(
            document.worker.pool.is_none(),
            "naming the task ceiling does not name a pool"
        );
    }

    #[kithara::test(native)]
    fn a_worker_pool_key_names_the_owned_mode() {
        let document: Document = serde_yaml_ng::from_str(
            "worker:\n  pool:\n    mode: owned\n    name: analysis\n    threads: 2\n",
        )
        .expect("a valid compute-pool document parses");

        match document.worker.pool {
            Some(ComputePool::Owned { name, threads }) => {
                assert_eq!(name, "analysis");
                assert_eq!(threads.get(), 2);
            }
            other => panic!("expected an owned compute pool, got {other:?}"),
        }
    }

    #[kithara::test(native)]
    fn a_crossfade_duration_in_seconds_parses() {
        let document: Document = serde_yaml_ng::from_str(
            "queue:\n  settings:\n    crossfade:\n      duration: { unit: seconds, value: 3.0 }\n",
        )
        .expect("tagged seconds crossfade duration parses");
        let length = document
            .queue
            .settings
            .crossfade
            .duration
            .expect("duration was named");
        assert!(
            matches!(length, kithara::play::CrossfadeLength::Seconds(s) if (s - 3.0).abs() < f32::EPSILON),
            "seconds duration deserializes with authored unit"
        );
    }

    #[kithara::test(native)]
    fn a_crossfade_duration_in_bars_parses() {
        let document: Document = serde_yaml_ng::from_str(
            "queue:\n  settings:\n    crossfade:\n      duration: { unit: bars, value: 4 }\n",
        )
        .expect("tagged bars crossfade duration parses");
        let length = document
            .queue
            .settings
            .crossfade
            .duration
            .expect("duration was named");
        assert!(
            matches!(length, kithara::play::CrossfadeLength::Bars(b) if b.get() == 4),
            "bars duration deserializes with authored unit"
        );
    }
}
