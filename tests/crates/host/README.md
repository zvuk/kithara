# kithara-host-tests

Host mixing, mix-tap, deck FX, deck membership, underrun, and offline recording tests that need a rendered session live in [`tests`](tests).

Host ownership contracts that need no rendering are crate tests in `kithara-host`.

## Usage

```sh
just test run --lane=host --narrow='package(kithara-host-tests)'
```
