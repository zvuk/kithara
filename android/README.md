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

## Install from Maven

Use the repository that hosts your SDK version, Google Maven, and Maven Central.
For a local build, run this command from the workspace root.

```bash
./android/gradlew -p android :lib:publishToMavenLocal :okhttp:publishToMavenLocal
```

For that build, enable the local Maven repository in the consumer project.
Use the version in the workspace manifest. Choose one line.

```kotlin
implementation("com.kithara:kithara:0.0.1-alpha5")
implementation("com.kithara:kithara-okhttp:0.0.1-alpha5")
```

Core resolves JNA, coroutines, and AndroidX annotations. Supply your own
`HttpTransport`. The OkHttp adapter adds core and OkHttp. Neither pulls in Media3.

Run `python3 android/maven-test/check.py` with Python 3.11 or later to check
both POMs and build a consumer from a temporary Maven repository.

## Check a release

Use the workspace version in the Swift and npm manifests. Run
`just release changelog <version>` before you commit the release changes.
Run `just tooling xtask release verify-coherence --version <version>` to check
both Maven publications, the three manifests, and the latest changelog entry.
The tag step reads the release commit and the Maven coordinate in each AAR.
It sets the Swift checksum from the XCFramework archive.

On macOS, run `just tooling xtask release verify-swift` for a published version.
The command resolves the consumer package and checks that only
`KITHARA_DOCS=1` adds the DocC plugin.

## Install standalone AARs

Use the core AAR and its dependencies. Add each optional row as a unit.
The Kotlin plugin adds the standard library.

| File | Required libraries |
| --- | --- |
| `kithara.aar` | `net.java.dev.jna:jna:5.18.1@aar`, `org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2`, `androidx.annotation:annotation:1.9.1` |
| `kithara-okhttp.aar` | Core and `com.squareup.okhttp3:okhttp:4.12.0` |
| `kithara-media3.aar` | Core, `androidx.media3:media3-common:1.9.4`, `androidx.media3:media3-session:1.9.4` |

For example, install core and the OkHttp adapter together.

```kotlin
dependencies {
    implementation(files("libs/kithara.aar"))
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
    implementation("androidx.annotation:annotation:1.9.1")
    implementation(files("libs/kithara-okhttp.aar"))
    implementation("com.squareup.okhttp3:okhttp:4.12.0")
}
```

## Quick Start

For remote audio, add this permission inside the app manifest.

```xml
<uses-permission android:name="android.permission.INTERNET" />
```

Pass the app's OkHttp client to the adapter.

```kotlin
Kithara.initialize(applicationContext, OkHttpTransport(okHttpClient))
val player = KitharaPlayer()
player.insert(KitharaPlayerItem("https://example.com/track.mp3"))
player.play()
```

Requests use the app HTTP client (TLS, proxies, cookies, pooling). Other
clients implement `com.kithara.net.HttpTransport`. A second different transport
throws.

## Usage

```kotlin
player.pause()
player.playingRate = 1.5f
player.seek(30.0)
val position = player.state.value.currentTime
val hls = KitharaPlayerItem(
    url = "https://example.com/stream.m3u8",
    preferredPeakBitrate = 256_000.0,
    additionalHeaders = mapOf("Authorization" to "Bearer <token>"),
)
val store = AssetStore(root = application.filesDir.resolve("kithara-cache").absolutePath)
val cached = KitharaPlayer(config = KitharaPlayer.Config(store = store))
```

## Demo App

Run [`example`](example) with `just platform android run`.

## License

Licensed under [Apache-2.0](../LICENSE-APACHE) or [MIT](../LICENSE-MIT), at your option.
