# kithara-queue-zvuk-tests

Tests Zvuk cipher, DRM, and production-stream contracts through the queue.

The offline cipher suite runs by default; public CDN and corporate-network
checks retain the `network` and `network-manual` feature gates.

## Usage

```sh
just test run --lane=queue --narrow='package(kithara-queue-zvuk-tests)'
just test run --lane=network --narrow='package(kithara-queue-zvuk-tests)'
```
