use std::collections::BTreeSet;

use bon::Builder;
use kithara_derive::Patch;

#[cfg(any(feature = "render", feature = "vello"))]
use crate::draw::DrawBuffers;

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
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod document_tests {
    use kithara_test_utils::kithara;
    use kithara_ui_draw::{DrawPoolLimits, DrawPoolLimitsPatch};

    use super::{LimitsPatch, UiConfig, UiConfigPatch};
    #[cfg(any(feature = "render", feature = "vello"))]
    use crate::draw::DrawBuffers;

    /// `deny_unknown_fields` arrives through `#[patch(attribute(...))]`,
    /// which emits its token stream verbatim -- only a bogus key proves the
    /// attribute survived generation. `limits`, `max_arena_bytes` and
    /// `screen_cache` are `UiConfigPatch`'s only declared fields, and
    /// `palette` is neither a substring of any of them nor contains one.
    #[kithara::test(native)]
    fn an_unknown_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("palette: dark\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("palette"), "{error}");
    }

    /// `custom_kinds` exists on `UiConfig` but must stay unreachable from
    /// documents. Registering a kind requires code, not config. Document
    /// values would fail builds without that registration.
    #[kithara::test(native)]
    fn the_code_owned_custom_kinds_field_is_not_a_document_key() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("custom_kinds: [gallery]\n")
            .expect_err("a code-registered set must not be document-settable");

        assert!(error.to_string().contains("custom_kinds"), "{error}");
    }

    /// `draw_buffers` exists on `UiConfig` but must stay unreachable from
    /// documents. It is built from [`DrawPoolLimits`], set by its own
    /// top-level section (`Config::ui` in `kithara-app`). Document values
    /// would be overwritten before compiling.
    #[cfg(any(feature = "render", feature = "vello"))]
    #[kithara::test(native)]
    fn the_built_draw_buffers_field_is_not_a_document_key() {
        let error = serde_yaml_ng::from_str::<UiConfigPatch>("draw_buffers: null\n")
            .expect_err("a built value must not be document-settable");

        assert!(error.to_string().contains("draw_buffers"), "{error}");
    }

    #[kithara::test(native)]
    fn the_arena_byte_cap_lands_without_moving_the_screen_cache() {
        let patch: UiConfigPatch =
            serde_yaml_ng::from_str("max_arena_bytes: 131072\n").expect("the document types");
        // Seeded off a value the default does not produce, so a whole-struct
        // `apply` that rebuilt every unnamed field from `Default` cannot pass
        // this assertion by coincidence.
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

    /// `LimitsPatch` rejects unknown keys independent of `UiConfigPatch`.
    /// Its only fields are `max_bytes`, `max_depth`, and `max_nodes`.
    /// `ceiling` shares no substring with them.
    #[kithara::test(native)]
    fn an_unknown_limits_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<LimitsPatch>("ceiling: 4\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("ceiling"), "{error}");
    }

    /// `DrawPoolLimitsPatch` rejects unknown keys on its own. Its fields
    /// are `max_bytes`, `max_buffers`, `command_capacity`,
    /// `path_capacity`, and `text_capacity`. `cushion` shares no substring
    /// with them. `max_bytes` also exists on `Limits` (256 `KiB`, not 64
    /// `MiB`), so it would not distinguish structs.
    #[kithara::test(native)]
    fn an_unknown_draw_pool_field_is_rejected_and_named() {
        let error = serde_yaml_ng::from_str::<DrawPoolLimitsPatch>("cushion: 4\n")
            .expect_err("a typo must not be silently ignored");

        assert!(error.to_string().contains("cushion"), "{error}");
    }

    /// The path this task exists for: a `DrawPoolLimits` a document names
    /// reaches the `DrawBuffers` a `UiConfig` is built with. `max_buffers`
    /// names `DrawPoolLimits`, not `Limits.max_bytes` (256 `KiB` default) --
    /// this struct's own `max_bytes` default is 64 `MiB`.
    #[cfg(any(feature = "render", feature = "vello"))]
    #[kithara::test(native)]
    fn a_draw_pool_limits_document_reaches_the_draw_buffers_a_ui_config_is_built_with() {
        let patch: DrawPoolLimitsPatch =
            serde_yaml_ng::from_str("max_buffers: 4\n").expect("the document types");
        let mut limits = DrawPoolLimits::default();
        // Seeded off a value the default does not produce, so an `apply`
        // that rebuilt every unnamed field from `Default` cannot pass this
        // assertion by coincidence.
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
