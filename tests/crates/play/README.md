# kithara-play-tests

Tests player core lifecycle, track advancement, parameter smoothing, and worker load.

Quality-switch continuity lives in `kithara-play-quality-switch-tests`, resource regressions live in `kithara-play-resource-tests`, seek regressions live in `kithara-play-seek-tests`, and sustained real-time continuity stress lives in `kithara-play-stress-tests`.

Run this package's tests with `just test run --lane=play --narrow='package(kithara-play-tests)'`.

## Usage

```sh
just test run --lane=play --narrow='package(kithara-play-tests)'
```
