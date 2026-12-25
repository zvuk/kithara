import Foundation
import Kithara

// MARK: - DRM provider config (mirrors `crates/kithara-app/app.yaml`)

/// Mirrored from `crates/kithara-app/app.yaml` `drm.providers`.
struct DrmProvider {
    let name: String
    /// Include exact host and `*.host` when keys live on the bare host.
    let domains: [String]
    let cipherKey: String
    let salt: String
    let headers: [String: String]
}

/// Builds providers from baked secrets; omits empty slots.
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

final class ClosureKeyProcessor: KeyProcessor, @unchecked Sendable {
    private let decrypt: (Data, String) -> Data

    init(decrypt: @escaping (Data, String) -> Data) {
        self.decrypt = decrypt
    }

    func processKey(_ key: Data, salt: String) -> Data {
        decrypt(key, salt)
    }
}
