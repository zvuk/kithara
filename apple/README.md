<div align="center">

<img src="../logo.svg" alt="kithara" width="300">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](../LICENSE-MIT)

</div>

# Kithara for Apple

Swift package for iOS/macOS (queue, volume, mute, seek, ABR) over a UniFFI
Rust XCFramework.

## Installation

Root `Package.swift` exports `Kithara`, `KitharaFFI` (UniFFI), and `KitharaRx`
(RxSwift) backed by `KitharaFFIInternal`. Depend on
`https://github.com/zvuk/kithara` at a
[release](https://github.com/zvuk/kithara/releases), or embed
`Kithara.xcframework.zip`.

**Trap:** `KITHARA_LOCAL_DEV` only overrides selection. Unset, `Package.swift`
uses local `apple/KitharaFFIInternal.xcframework` if present. Set `=0` or delete
it to use the release.

## Build

```bash
just platform apple xcframework [--profile debug]
just platform apple demo
just platform apple xcode
just platform apple ios
just platform apple test
just platform apple doc
just platform apple integration-regressions [name]
```

Output: `apple/KitharaFFIInternal.xcframework`. Release ships
`macos-arm64_x86_64`, `ios-arm64`, `ios-arm64_x86_64-simulator`. Debug ships
only `ios-arm64-simulator`; pass `ARCHS=arm64`.

- `test` and `integration-regressions` need `KITHARA_TEST_SERVER_URL`
  (`KITHARA_IOS_DESTINATION` overrides simulator).
- Recipe disables explicit modules to avoid `SwiftShims` clashes. Pins:
  `.config/ci-pins.toml`.

## Usage

```swift
import Kithara

let player = KitharaPlayer()
try player.insert(KitharaPlayerItem(url: "https://example.com/a.mp3"))
try player.insert(second, after: first)
player.play(); player.pause(); player.stop() // drops current item only
player.volume = 0.5; player.isMuted = true; player.playingRate = 1.5
player.seek(to: 30.0, tolerance: nil, completionHandler: callback)
```

### DRM (HLS-AES) and options

Set `keyRules`, `authToken`, crossfade in `Config`; update with `setupHlsAes`,
`setupNetwork`, `crossfadeDuration`. Run `await player.load(item)` before
inserting auth items (`await item.load()` if detached; HLS fetches playlists
only).

```swift
final class SaltedCipher: KeyProcessor, @unchecked Sendable {
    let cipherKey: String
    init(cipherKey: String) { self.cipherKey = cipherKey }
    func processKey(_ key: Data, salt: String) -> Data {
        Cipher(key: cipherKey + salt).decrypt(key)
    }
}
let player = KitharaPlayer(config: .init(
    keyRules: [.wildcard(processor: SaltedCipher(cipherKey: key))],
    authToken: "<token>"
))
player.updatePeakBitrate(wifi: 2_000_000, cellular: 500_000)
let item = KitharaPlayerItem(url: hlsURL, preferredPeakBitrate: 256_000)
```

Subscribe on `player.eventPublisher` (`DispatchQueue.main`).

### Cache layout

```swift
let layouts = AssetLayoutRegistry()
layouts.register(MyFileAssetLayout(), for: .file)
layouts.register(MyHlsAssetLayout(), for: .hls)
let store = AssetStore(root: appSupportDir.path, layouts: layouts)
let player = KitharaPlayer(config: .init(store: store))
```

Defaults share `AssetStore.shared`. `AssetStore` snapshots layouts once; Rust
rejects invalid `AssetLayout` paths. For query identity, register
`AssetLayouts.queryIdentity(rules: [CacheIdentityRule(domains: [...], queryParameters: [...])])`.

## Demo and Playground

[`Examples/KitharaDemo`](Examples/KitharaDemo): `just platform apple demo`.
[Playground](Examples/KitharaDemo/KitharaPlayground.playground): build debug
XCFramework, then `KITHARA_LOCAL_DEV=1 open Package.swift`.

## License

Licensed under [Apache-2.0](../LICENSE-APACHE) or [MIT](../LICENSE-MIT), at your option.
