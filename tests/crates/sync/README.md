# kithara-sync-tests

Tests runtime synchronization, linked playback, staging, and provider materialization.

Static PCM oracle decisions live in `kithara-sync-oracle-tests`.
Run with `just test run -p kithara-sync-tests --test sync`.

## Usage

```sh
just test run --lane=sync --narrow='package(kithara-sync-tests)'
```
