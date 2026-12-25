<div align="center">

<img src="../logo.svg" alt="kithara" width="300">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](../LICENSE-MIT)

</div>

# Kithara for Android

Kotlin bindings: queue playback, seek, ABR, audio focus, route hygiene, and
`StateFlow` state. Ships `kithara.aar` (`arm64-v8a`, `x86_64`),
`kithara-okhttp.aar`, and optional `kithara-media3.aar` (Media3 session and
service).

## Build

```bash
just platform android       # JNI + Kotlin bindings, debug
just platform android aar   # release AARs
just platform android run   # launch demo
just platform android test  # emulator tests
```

Build once before IDE sync for generated bindings. `test` saves reports in
`target/android-test/run-*`.

## Installation

AARs omit dependency metadata; declare them in the app:

```kotlin
dependencies {
    implementation(files("libs/kithara.aar"))
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
    implementation(files("libs/kithara-okhttp.aar"))
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
    implementation(files("libs/kithara-media3.aar"))
    implementation("androidx.media3:media3-common:1.9.4")
    implementation("androidx.media3:media3-session:1.9.4")
}
```

Core `kithara.aar` carries zero Media3 deps.

## Quick Start

```kotlin
Kithara.initialize(applicationContext, OkHttpTransport(okHttpClient))
val player = KitharaPlayer()
lifecycleScope.launch {
    player.insert(KitharaPlayerItem("https://example.com/track.mp3"))
    player.play()
}
```

Requests use the app HTTP client (TLS, proxies, cookies, pooling). Other
clients implement `com.kithara.net.HttpTransport`. A second different transport
throws.

## Usage

```kotlin
player.pause(); player.playingRate = 1.5f; player.seek(30.0)
lifecycleScope.launch { player.state.collect { println("${it.status} ${it.currentTime}s") } }
val hls = KitharaPlayerItem(
    url = "https://example.com/stream.m3u8",
    preferredPeakBitrate = 256_000.0,
    additionalHeaders = mapOf("Authorization" to "Bearer <token>"),
)
val store = AssetStore(root = application.filesDir.resolve("kithara-cache").absolutePath)
val cached = KitharaPlayer(config = KitharaPlayer.Config(store = store))
```

## Demo App

[`example`](example) runs with `just platform android run`. Contracts:
[wiki](https://github.com/zvuk/kithara/wiki/kithara-android).

## License

Licensed under [Apache-2.0](../LICENSE-APACHE) or [MIT](../LICENSE-MIT), at your option.
