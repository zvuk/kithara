<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-analyze

Analyze a batch of audio tracks and export one record per track as JSON v1 or
as a binary v1 analysis document. Sources open through Kithara file and HLS
loaders at the decoded native sample rate. Offline analysis disables playback
gapless trimming and keeps the decoder raw source frame axis. The default
analysis includes waveform, beat, key, energy, loudness and bounds.

## Usage

```sh,doctest
cargo run --locked --profile test-release -p kithara-analyze -- --help
```

```sh
cargo run -p kithara-analyze -- /music/one.flac https://host/two.mp3
cargo run -p kithara-analyze -- --artifacts beat,key --jobs 4 --out ./analysis - < tracks.ndjson
cargo run -p kithara-analyze -- --format binary --out ./analysis /music/one.flac
cargo run -p kithara-analyze --features beat-cuda -- --beat-backend cuda /music/one.flac
```

Paths and URLs use the file stem as their identifier. With `-`, standard input
contains one object per line:

```json
{"id":"one","src":"/music/one.flac"}
{"id":"two","src":"https://host/two.mp3"}
```

Identifiers must be distinct single file names. The tool validates all input
before analysis starts. `--jobs` defaults to the available processor count.
Records write in completion order. One job processes the input in order.

`--artifacts` selects a non-empty comma-separated subset of `waveform`, `beat`,
`key`, `energy`, `loudness` and `bounds`. The default is the full set.
`--waveform-fold` is a positive integer, 1 by default. `--energy-step-ms` is a
positive integer, 250 by default.

Each track snaps `--energy-step-ms` to the nearest positive window count for its
sample rate. At 48 kHz, 250 ms selects four windows and a 256 ms energy frame.
`--format json` (default) or `--format binary` selects the encoding.
`--format binary` requires `--out`. `--include-raw-beats` keeps detector beat
markers in a binary record.

`--beat-backend cpu` (default) or `cuda` selects the detector runtime.
`--beat-backend cuda` requires the `beat-cuda` feature and otherwise exits 2.
CUDA flags are `--cuda-device` (default 0), `--ort-library`,
`--cuda-batch-size` (default 8) and `--cuda-tf32`. Startup initializes one
ONNX Runtime environment. A missing library or detector init failure exits 1.

Without `--out`, stdout contains one JSON line per record. A complete or
incomplete line is an envelope with `id`, `src`, `status` and `analysis`.
`analysis` is the compact JSON v1 document.

`--out DIR` writes `<id>.json` with only that document, so
`TrackAnalysis::from_json` reads it. Binary files are `<id>.analysis`.
Publication does not replace an occupied path. Conflicts keep the existing file
and exit 1.

The decoder uses the platform default. With `symphonia`, pass `--symphonia`
to select Symphonia for one batch.

### Pop mixing baseline

The [pop mixing guide](../kithara-analyze/docs/pop-mixing.md) describes the public
controls, private corpus, and independent scoring receipts.

### Formats

A compact JSON v1 document starts with `"v": 1` and includes provenance when
known. Selected artifacts appear as `grid`, `beat_confidence`, `key`,
`energy`, `loudness`, `bounds` and `waveform`. Absent artifacts stay omitted.
A stdout envelope adds `grid_unavailable` when beat is selected and the pass
published no grid.

Failed stdout records carry `id`, `src`, `status: "failed"` and `error`.
Cancelled stdout records carry `id`, `src` and `status: "cancelled"`.

A binary record is a `TrackAnalysis` snapshot written by `write_with_fields`.
Read it with `TrackAnalysis::try_from(&[u8])`. A failed or cancelled track
writes no JSON directory file and no binary file. A warning on stderr names
its `id`, `src`, `status` and, for a failure, the `cause`.

SIGINT cancels in-flight tracks, preserves written records and leaves queued
tracks without records. Exit codes are 0 for complete or incomplete records,
1 for failure, cancellation or detector initialization, and 2 for invalid
input or options.

## Features

Default features are `beat-nn-small`, `symphonia` and `fdk-aac`. Alternative
beat features are `beat-nn-full`, `beat-nn-full-int8` and `beat-dsp`.
`beat-cuda` enables the CUDA detector runtime.

```sh
cargo build -p kithara-analyze --release --no-default-features --features beat-nn-full,symphonia,fdk-aac
```

The beat fingerprint identifies the selected model.

## Integration

The [kithara-analysis contract](https://github.com/zvuk/kithara/wiki/kithara-analysis)
owns analysis snapshots, fingerprints and terminal outcomes.
