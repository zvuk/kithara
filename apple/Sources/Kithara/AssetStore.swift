import KitharaFFI

/// Asset identity passed to ``AssetLayout/root(source:)``.
public typealias AssetSource = FfiAssetSource

/// Resource identity passed to ``AssetLayout/path(resource:)``.
/// `.source` is direct-file media, `.url` covers HLS playlists, init segments,
/// media segments, and keys, and `.named` covers analysis and other derived
/// artifacts.
public typealias AssetResource = FfiAssetResource

/// Maps asset sources and resources to paths inside Kithara's cache.
///
/// Implementations must be `Sendable`, pure, deterministic, fast,
/// non-blocking, and non-throwing. Callbacks can run on background threads.
/// Returned paths must not contain query parameters, credentials, or secrets.
///
/// `root` runs once per new store scope. `path` runs once per new resource
/// key. Cache reads and writes with that key do not call either callback
/// again. A `.url` resource contains the full URL; custom layouts must keep
/// required query identity without raw query text.
///
/// `root` returns one non-empty component other than `_index`. `path` returns
/// a non-empty relative `/`-separated path with no component ending in `.tmp`.
/// Components are ASCII, at most 96 bytes, and never `.` or `..`. They cannot
/// end in a dot or space, use Windows device names, or contain control bytes
/// or `< > : " / \ | ? *`. Reserved-name checks are case-insensitive. Invalid
/// output fails scope or key creation without fallback or rewriting.
public typealias AssetLayout = FfiAssetLayout

/// Query parameters included in cache identity for exact, `*.domain`, or `*`
/// domain matches.
public struct CacheIdentityRule: Sendable {
    /// Hosts the rule applies to: an exact host, `*.domain` for its
    /// subdomains, or `*` for every host.
    public let domains: [String]
    /// Names of the query parameters that stay part of the cache identity of
    /// a URL on a matching host.
    public let queryParameters: [String]

    /// Creates a rule keeping `queryParameters` in the cache identity of URLs
    /// on `domains`.
    public init(domains: [String], queryParameters: [String]) {
        self.domains = domains
        self.queryParameters = queryParameters
    }

    fileprivate var ffiValue: FfiCacheIdentityRule {
        FfiCacheIdentityRule(domains: domains, queryParameters: queryParameters)
    }
}

/// Built-in Rust-owned asset layouts.
public enum AssetLayouts {
    /// Creates a layout whose first matching domain rule selects the query
    /// parameters used for cache identity.
    public static func queryIdentity(rules: [CacheIdentityRule]) -> AssetLayout {
        queryIdentityLayout(rules: rules.map(\.ffiValue))
    }
}

/// Playback source whose default asset layout can be replaced.
public enum AssetLayoutTarget: Sendable {
    /// Direct-file playback.
    case file
    /// HTTP Live Streaming playback.
    case hls

    fileprivate var ffiValue: FfiAssetLayoutTarget {
        switch self {
        case .file:
            .file
        case .hls:
            .hls
        }
    }
}

/// Rust-owned registry of protocol-specific asset layouts.
///
/// A target has at most one layout. Registration is routed to Rust
/// immediately, and registering another layout for the same target replaces
/// the previous registration.
public final class AssetLayoutRegistry: @unchecked Sendable {
    let inner: FfiAssetLayoutRegistry

    /// Creates an empty registry that keeps Kithara's default layouts.
    public init() {
        self.inner = FfiAssetLayoutRegistry()
    }

    /// Registers `layout` for `target`, replacing an existing registration.
    public func register(_ layout: AssetLayout, for target: AssetLayoutTarget) {
        inner.register(target: target.ffiValue, layout: layout)
    }
}

/// Rust-owned asset store that can be shared by more than one player.
public typealias AssetStore = FfiAssetStore

extension FfiAssetStore {
    /// The process-wide store used by default player configurations.
    public static let shared = FfiAssetStore()

    /// Creates a store with a snapshot of `layouts`.
    /// A nil root uses Documents/Files/Kithara on iOS and the native default elsewhere.
    public convenience init(root: String? = nil, layouts: AssetLayoutRegistry = .init()) {
        self.init(root: root, layouts: layouts.inner)
    }
}
