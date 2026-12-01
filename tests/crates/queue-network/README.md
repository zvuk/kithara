# kithara-queue-network-tests

Tests queue playback against live network streams and a real output device.

Public network checks retain the `network` feature gate; device checks retain
the `network-manual` gate. No live test runs in the default suite.

## Usage

```sh
just test run --lane=network --narrow='package(kithara-queue-network-tests)'
just test run --lane=network-manual --narrow='package(kithara-queue-network-tests)'
```
