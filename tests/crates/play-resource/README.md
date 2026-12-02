# kithara-play-resource-tests

Tests player resource lifecycle, downloader, and HLS playback regressions.

Local fixture regressions run by default; live corporate-network cases stay behind the `network-manual` feature.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-resource-tests)'`.

## Usage

```sh
just test run --lane=play --narrow='package(kithara-play-resource-tests)'
```
