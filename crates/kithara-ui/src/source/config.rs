use std::collections::BTreeSet;

use bon::Builder;
use kithara_derive::Patch;

#[cfg(any(feature = "render", feature = "vello"))]
use crate::{draw::DrawBuffers, render::ArtBackend};

#[derive(Builder, Clone, Debug, PartialEq, Patch)]
#[builder(state_mod(vis = "pub"))]
#[non_exhaustive]
#[derive(kithara_derive::BuiltDefault)]
pub struct Limits {
    #[builder(default = 256 * 1024)]
    pub max_bytes: usize,
    #[builder(default = 8)]
    pub max_depth: usize,
    #[builder(default = 10_000)]
    pub max_nodes: usize,
}

/// Compiled screens the retained host keeps while a document turns between
/// its pages. The immediate host compiles both deck layouts up front and
/// keeps no screen cache of its own, so it never reads this.
///
/// Seven gallery pages take over 2 ms to compile, causing hitches on
/// revisit. A cap of eight caches every page today while bounding large
/// packages.
pub const SCREEN_CACHE: usize = 8;

/// Canonical compile configuration and its resource limits.
#[derive(Builder, Clone, Debug, PartialEq, Patch)]
#[builder(state_mod(vis = "pub"))]
#[non_exhaustive]
#[derive(kithara_derive::BuiltDefault)]
pub struct UiConfig {
    /// The extension kinds the application registers with its hosts.
    ///
    /// Documents naming a `Custom` kind absent here fail at compile time,
    /// so hosts never receive unknown extensions.
    ///
    /// Not a document key. Registering a kind requires code
    /// (`CustomKinds::names`, built from mounted hosts). Putting it in a
    /// document would fail builds without that kind.
    #[builder(default)]
    #[patch(skip)]
    pub custom_kinds: BTreeSet<String>,
    /// The context menu ids the application answers with.
    ///
    /// Documents naming a `context` menu absent here fail at compile time,
    /// so hosts never receive a request nothing can answer.
    #[builder(default)]
    #[patch(skip)]
    pub context_menus: BTreeSet<String>,
    #[builder(default)]
    #[patch(nested)]
    pub limits: Limits,
    #[builder(default = 64 * 1024)]
    pub max_arena_bytes: usize,
    /// Compiled screens a host keeps while a document turns between its pages.
    ///
    /// A page is compiled when it is first shown, and kept so that turning
    /// back to it costs nothing. The screen being shown counts as one of
    /// these, so a depth of one keeps no page a host has left.
    ///
    /// Read only by the retained host, through `Screens::new` in
    /// `app::embed::Ui::new`. The immediate host compiles both deck layouts
    /// eagerly at startup and keeps no screen cache, so it never consults
    /// this field.
    #[builder(default = SCREEN_CACHE)]
    pub screen_cache: usize,
    /// Pools shared by every document compiled against this configuration.
    /// Build once per host: cloning one family preserves retained buffers across
    /// pages and skin changes instead of rebuilding per-document pool families.
    /// The default creates a family for one host/page. This built value is not a
    /// document key; documents configure [`DrawPoolLimits`](crate::source::DrawPoolLimits).
    #[cfg(any(feature = "render", feature = "vello"))]
    #[builder(default)]
    #[patch(skip)]
    pub draw_buffers: DrawBuffers,
    /// Backend that admits control images before mount.
    #[cfg(feature = "render")]
    #[builder(default)]
    #[patch(skip)]
    pub art_backend: ArtBackend,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod document_tests {
    use kithara_test_utils::kithara;
    use kithara_ui_draw::{DrawPoolLimits, DrawPoolLimitsPatch};

    use super::{LimitsPatch, UiConfig, UiConfigPatch};
    #[cfg(any(feature = "render", feature = "vello"))]
    use crate::draw::DrawBuffers;

    #[kithara::test(native)]
    fn an_unknown_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("palette: dark\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("palette"), "{error}");
    }

    #[kithara::test(native)]
    fn the_code_owned_custom_kinds_field_is_not_a_document_key() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("custom_kinds: [gallery]\n")
            .expect_err("a code-registered set must not be document-settable");

        assert!(error.to_string().contains("custom_kinds"), "{error}");
    }

    #[kithara::test(native, cfg(any(feature = "render", feature = "vello")))]
    fn the_built_draw_buffers_field_is_not_a_document_key() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("draw_buffers: null\n")
            .expect_err("a built value must not be document-settable");

        assert!(error.to_string().contains("draw_buffers"), "{error}");
    }

    #[kithara::test(native)]
    fn the_arena_byte_cap_lands_without_moving_the_screen_cache() {
        let patch: UiConfigPatch =
            serde_yaml_ng::from_str("max_arena_bytes: 131072\n").expect("the document types");
        let mut config = UiConfig {
            screen_cache: 3,
            ..UiConfig::default()
        };

        config.apply(patch);

        assert_eq!(config.max_arena_bytes, 131_072);
        assert_eq!(
            config.screen_cache, 3,
            "a field the document does not name must keep its seeded value"
        );
    }

    #[kithara::test(native)]
    fn a_limits_section_reaches_the_nested_limits_without_moving_max_nodes() {
        let patch: UiConfigPatch =
            serde_yaml_ng::from_str("limits:\n  max_depth: 12\n").expect("the document types");
        let mut config = UiConfig::default();
        config.limits.max_nodes = 42;

        config.apply(patch);

        assert_eq!(config.limits.max_depth, 12);
        assert_eq!(
            config.limits.max_nodes, 42,
            "a nested field the document does not name must keep its seeded value"
        );
    }

    #[kithara::test(native)]
    fn an_unknown_limits_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<LimitsPatch>("ceiling: 4\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("ceiling"), "{error}");
    }

    #[kithara::test(native)]
    fn an_unknown_draw_pool_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<DrawPoolLimitsPatch>("cushion: 4\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("cushion"), "{error}");
    }

    #[kithara::test(native, cfg(any(feature = "render", feature = "vello")))]
    fn a_draw_pool_limits_document_reaches_the_draw_buffers_a_ui_config_is_built_with() {
        let patch: DrawPoolLimitsPatch =
            serde_yaml_ng::from_str("max_buffers: 4\n").expect("the document types");
        let mut limits = DrawPoolLimits::default();
        limits.command_capacity = 7;

        limits.apply(patch);

        let config = UiConfig::builder()
            .draw_buffers(DrawBuffers::new(limits))
            .build();

        assert_eq!(config.draw_buffers.limits().max_buffers, 4);
        assert_eq!(
            config.draw_buffers.limits().command_capacity,
            7,
            "a field the document does not name must keep its seeded value"
        );
    }
}
