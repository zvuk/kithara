# kithara-decode-tests

Integration tests for codec regressions, priming delay, visible duration, MP3 grid clock, fixture decoding, and phase continuity through `kithara::decode`.

Regular and fixture-heavy decoder contracts live in [`tests`](tests); seek and timeline coverage lives in `kithara-decode-seek-tests`, and gapless decoder coverage lives in `kithara-decode-gapless-tests`.

## Usage

```sh
just test run --lane=decode --narrow='package(kithara-decode-tests)'
```
