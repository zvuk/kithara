import Foundation
import Kithara

// MARK: - DRM provider config (mirrors `crates/kithara-app/app.yaml`)

/// Per-provider DRM configuration, mirrored from
/// `crates/kithara-app/app.yaml`'s `drm.providers` list. Each
/// provider has its own cipher key, X-Encrypted-Key salt format,
/// HTTP headers, and domain matcher.
///
/// Without registering BOTH providers here, prod (zvuk.com) and stage
/// (zvq.me) tracks fail with HTTP 418 (WAF rejecting wrong-format
/// salt) or HTTP 401 (missing X-Auth-Token).
struct DrmProvider {
    /// Display name (matches `app.yaml`'s `name:` field).
    let name: String
    /// Domain patterns: `zvuk.com` (exact) or `*.zvuk.com` (subdomain
    /// wildcard). Must list both forms when the key URL lives on the
    /// bare host but media is on subdomains.
    let domains: [String]
    /// Bytes of the cipher master key. The runtime decryptor builds
    /// the working cipher from `cipherKey + salt` on every decrypt.
    let cipherKey: String
    /// Rust-core generated `X-Encrypted-Key` salt for this provider.
    let salt: String
    /// Static HTTP headers attached to every request matched by this
    /// provider (playlist, segment, key URL).
    let headers: [String: String]
}

/// Build the prod + stage providers from secrets baked into the
/// binary by `scripts/bake-secrets.swift`. If a slot was empty at
/// build time (missing `.env` entry / process env), the provider is
/// omitted — the player will surface a key-fetch failure when an
/// item from that domain loads, the same behaviour `kithara-app`
/// (Rust binary) shows.
func bundledDrmProviders() -> [DrmProvider] {
    var providers: [DrmProvider] = []

    if let prod = makeDrmProvider(
        name: "zvuk-prod",
        domains: ["zvuk.com", "*.zvuk.com"],
        cipherKey: GeneratedSecrets.prodCipherKey,
        salt: drmLowercaseHexSalt(),
        authToken: GeneratedSecrets.prodAuthToken,
        spZvToken: GeneratedSecrets.prodSpZvToken
    ) {
        providers.append(prod)
    }

    if let stage = makeDrmProvider(
        name: "zvuk-stage",
        domains: ["zvq.me", "*.zvq.me"],
        cipherKey: GeneratedSecrets.stageCipherKey,
        salt: drmAsciiAlphanumericSalt(),
        authToken: GeneratedSecrets.stageAuthToken
    ) {
        providers.append(stage)
    }

    return providers
}

/// Build a provider when `cipherKey` is non-empty; omit optional headers that are empty.
private func makeDrmProvider(
    name: String,
    domains: [String],
    cipherKey: String,
    salt: @autoclosure () -> String,
    authToken: String,
    spZvToken: String = ""
) -> DrmProvider? {
    guard !cipherKey.isEmpty else { return nil }
    var headers: [String: String] = [
        "User-Agent": "OpenPlay - com.zvooq.openplay/4.30.0 (iPhone; iOS 17.5; Scale/3.00)"
    ]
    if !authToken.isEmpty { headers["X-Auth-Token"] = authToken }
    if !spZvToken.isEmpty { headers["X-SP-ZV"] = spZvToken }
    return DrmProvider(
        name: name,
        domains: domains,
        cipherKey: cipherKey,
        salt: salt(),
        headers: headers
    )
}

// MARK: - KeyProcessor closure adapter

/// Adapts a `(Data, String) -> Data` closure into a `KeyProcessor`
/// so that per-provider decryptors built from the baked cipher key
/// can be declared in `KitharaPlayer.Config.keyRules`.
final class ClosureKeyProcessor: KeyProcessor, @unchecked Sendable {
    private let decrypt: (Data, String) -> Data

    init(decrypt: @escaping (Data, String) -> Data) {
        self.decrypt = decrypt
    }

    func processKey(_ key: Data, salt: String) -> Data {
        decrypt(key, salt)
    }
}
