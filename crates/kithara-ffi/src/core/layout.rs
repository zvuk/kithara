/// FFI representation of an asset whose resources share one cache root.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiAssetSource {
    Remote {
        url: String,
        discriminator: Option<String>,
    },
    Local {
        path: String,
    },
}

/// FFI representation of one resource within an asset.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiAssetResource {
    /// Direct-file source bytes with their resolved extension.
    Source { extension: String },
    /// A URL-addressed resource such as a playlist, init, segment, or key.
    Url { url: String },
    /// A named derived artifact such as track analysis.
    Named { namespace: String, name: String },
}

/// Domain-scoped query parameters that identify remote media content.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
pub struct FfiCacheIdentityRule {
    /// Exact hosts, `*.domain` subdomain patterns, or `*`.
    pub domains: Vec<String>,
    /// Query parameter names included in the cache identity.
    pub query_parameters: Vec<String>,
}

/// Pure, deterministic, fast, non-blocking, non-throwing callbacks safe on
/// arbitrary background threads. Output must hold no query text, credentials,
/// or secrets. `root` runs once per store scope and `path` once per resource
/// key without repeating. Invalid output fails creation without rewriting or
/// falling back to the default layout. `root` is one non-empty component (not
/// `_index`); `path` is relative, `/`-separated, without `.tmp` endings.
/// Components are ASCII <= 96 bytes, ban `.`, `..`, trailing dot/space,
/// controls, `< > : " / \ | ? *`, and Windows devices (case-insensitive).
#[kithara::mock(api = FfiAssetLayoutMock)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    uniffi::export(with_foreign)
)]
pub trait FfiAssetLayout: Send + Sync {
    fn path(&self, resource: FfiAssetResource) -> String;
    fn root(&self, source: FfiAssetSource) -> String;
}
