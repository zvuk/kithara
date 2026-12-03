# kithara-play-seek-tests

Tests player seeking, middle-of-stream seek recovery, and seek hang regressions.

Fixture seek regressions run by default; live public-network seek hang checks stay behind the `network` feature.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-seek-tests)'`.

## Usage

```sh
just test run --lane=play --narrow='package(kithara-play-seek-tests)'
```
