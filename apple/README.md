<div align="center">

<img src="../logo.svg" alt="kithara" width="300">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](../LICENSE-MIT)

</div>

# Kithara for Apple

Swift package for iOS and macOS with an AVPlayer-style API: queue playback,
volume, mute, seek, and adaptive bitrate. UniFFI exposes the Rust core as an
XCFramework.

## Installation

The root `Package.swift` is the manifest, not this directory. It defines minimum
platforms and three products: `Kithara` (Swift API), `KitharaFFI` (internal
UniFFI bindings), and `KitharaRx` (optional RxSwift bridge over Combine). They
use `KitharaFFIInternal`, the Rust XCFramework binary target. Depend on
`https://github.com/zvuk/kithara` at a
[release tag](https://github.com/zvuk/kithara/releases), or add unpacked
`Kithara.xcframework.zip` to the app target.

**Binary selection trap.** `KITHARA_LOCAL_DEV` only *overrides* selection. When
unset, `Package.swift` uses local `apple/KitharaFFIInternal.xcframework` if
present, else the pinned release download. A stale local framework wins silently
over the tagged binary. Set `KITHARA_LOCAL_DEV` to `0` or delete the local
framework to use the release.

## Build

```bash
just platform apple xcframework                    # release
just platform apple xcframework --profile debug
just platform apple demo                           # build and launch the demo
just platform apple xcode                          # generate and open the demo project
just platform apple ios                            # xcodebuild the iOS demo scheme
just platform apple test                           # iOS unit tests
just platform apple integration-regressions [name]
just platform apple doc                            # DocC for Kithara and KitharaRx
```

Output lands at `apple/KitharaFFIInternal.xcframework`. Release includes
`macos-arm64_x86_64`, `ios-arm64`, and `ios-arm64_x86_64-simulator`. **Debug
includes only `ios-arm64-simulator`**, so a generic simulator destination fails
to link x86_64 symbols. Pin `ARCHS=arm64` for debug builds.

Traps:

- `test` and `integration-regressions` need `KITHARA_TEST_SERVER_URL` set to a
  running hermetic test server. They pick a simulator unless
  KITHARA_IOS_DESTINATION overrides it.
- Explicit modules cache SDK PCMs in a shared folder. On a cold cache, Xcode
  fails the demo scheme with a `SwiftShims` redefinition. The recipe disables
  explicit modules. Tool versions are pinned in `.config/ci-pins.toml`.

## Usage

### Playback and queue

```swift
import Kithara

let player = KitharaPlayer()
try player.insert(KitharaPlayerItem(url: "https://example.com/a.mp3"))
try player.insert(second, after: first)
player.remove(first); player.removeAllItems()

player.play(); player.pause()
player.stop()                    // pause + remove current item; preserve following items
player.advanceToNextItem()
player.volume = 0.5; player.isMuted = true
player.playingRate = 1.5         // target playback speed
player.seek(to: 30.0, tolerance: nil, completionHandler: MySeekCallback())

final class MySeekCallback: SeekCallback, @unchecked Sendable {
    func onComplete(finished: Bool) { print("Seek finished: \(finished)") }
}
```

### Network and DRM (HLS-AES)

Pass key rules, auth token, and crossfade window in `Config` for initial state.
Use `setupHlsAes`, `setupNetwork`, and `crossfadeDuration` to update them at
run time.

```swift
final class SaltedCipher: KeyProcessor, @unchecked Sendable {
    let cipherKey: String

    init(cipherKey: String) { self.cipherKey = cipherKey }

    // The rule's `salt` is attached to every outgoing request under
    // `X-Encrypted-Key`. Build the cipher from the same salt so it matches
    // the server's encryption.
    func processKey(_ key: Data, salt: String) -> Data {
        Cipher(key: cipherKey + salt).decrypt(key)
    }
}

let player = KitharaPlayer(
    config: KitharaPlayer.Config(
        keyRules: [.wildcard(processor: SaltedCipher(cipherKey: cipherKey))],
        authToken: "<token>"
    )
)
player.updatePeakBitrate(wifi: 2_000_000, cellular: 500_000)
```

Before inserting an authenticated item, run `await player.load(item)` to fill
`item.durationSec` with the player config. When detached, `await item.load()`
uses only the item config. For HLS, load reads playlists without keys or
segments. Item status events report readiness.

### Events

```swift
player.eventPublisher
    .receive(on: DispatchQueue.main)
    .sink { event in if case let .error(message) = event { print(message) } }
    .store(in: &cancellables)

item.eventPublisher.sink { /* same shape, per item */ }.store(in: &cancellables)

// Explicit preload is optional; insert can auto-load with player config.
Task { print("Playable: \(await item.load().isPlayable)") }
```

### Per-item options

```swift
let item = KitharaPlayerItem(url: hlsURL,
    preferredPeakBitrate: 256_000, preferredPeakBitrateForExpensiveNetworks: 0)
```

### Cache location and layout

```swift
let layouts = AssetLayoutRegistry()
layouts.register(MyFileAssetLayout(), for: .file)
layouts.register(MyHlsAssetLayout(), for: .hls)

let store = AssetStore(root: appSupportDirectory.path, layouts: layouts)
let player = KitharaPlayer(config: .init(store: store))
```

Default configs share `AssetStore.shared`. An explicit store owns a separate
root.

Ownership: `AssetStore` owns the outer cache directory and a frozen layout
snapshot. Later registrations affect only later stores, and one store serves
many players. An empty registry uses defaults.

`MyFileAssetLayout` and `MyHlsAssetLayout` implement `AssetLayout`. Rust keeps
their `root(source:)` and `path(resource:)` callbacks and rejects invalid paths
instead of rewriting them. The protocol docs own portable path rules.

For content identity in query parameters, register the built-in layout for
each protocol:

```swift
let queryIdentity = AssetLayouts.queryIdentity(rules: [
    CacheIdentityRule(
        domains: ["media.example", "*.cdn.example"],
        queryParameters: ["content_ref", "edition"]
    ),
    CacheIdentityRule(domains: ["*"], queryParameters: ["fallback_content_key"]),
])
layouts.register(queryIdentity, for: .file)
layouts.register(queryIdentity, for: .hls)
```

Rules match in order. Domains are exact hosts, `*.domain`, or `*`. Only listed
parameters change the cache root, so expiry parameters are ignored. The raw
query is not stored in cache paths.

## Demo and Playground

[`Examples/KitharaDemo`](Examples/KitharaDemo) plays MP3, AAC, FLAC, and HLS
URLs. Launch it with `just platform apple demo`. The
[playground](Examples/KitharaDemo/KitharaPlayground.playground) tests the core
API without the app. Build a debug XCFramework, then run
`KITHARA_LOCAL_DEV=1 open Package.swift` from the repo root.

## License

Licensed under either of [Apache License, Version 2.0](../LICENSE-APACHE) or
[MIT license](../LICENSE-MIT) at your option.
