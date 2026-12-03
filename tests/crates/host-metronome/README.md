# kithara-host-metronome-tests

Host metronome click timing, ducking, level, and tempo-ride beat-grid alignment tests live in [`tests`](tests).

Run this suite with `just test run -p kithara-host-metronome-tests`. Host ownership contracts that need no rendering remain crate tests in `kithara-host`.

## Usage

```sh
just test run --lane=host --narrow='package(kithara-host-metronome-tests)'
```
