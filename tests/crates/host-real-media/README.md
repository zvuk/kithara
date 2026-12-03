# kithara-host-real-media-tests

No-SYNC real-media host playback matrix and continuity oracles across decoded fixture tracks live in [`tests`](tests).

Run this suite with `just test run -p kithara-host-real-media-tests`. Host ownership contracts that need no rendering remain crate tests in `kithara-host`.

## Usage

```sh
just test run --lane=host --narrow='package(kithara-host-real-media-tests)'
```
