<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-analyze

Analyze a batch of audio tracks and export one record per track, as JSON or as
a binary analysis document. Sources open through Kithara's file and HLS loaders at their decoded native sample rate.
Offline analysis disables playback gapless trimming and keeps the decoder's raw source frame axis.
The reported media origin maps that axis to track-media seconds.
The default analysis includes waveform, beat and musical key.

Inspect the built analyzer's CLI without reading media or loading a model:

```sh,doctest
cargo run --locked --profile test-release -p kithara-analyze -- --help
```

```sh
cargo run -p kithara-analyze -- /music/one.flac https://host/two.mp3
cargo run -p kithara-analyze -- --artifacts beat,key --jobs 4 --out ./analysis - < tracks.ndjson
cargo run -p kithara-analyze -- --waveform-fold 10 /music/one.flac
cargo run -p kithara-analyze -- --format binary --out ./analysis /music/one.flac
```

Paths and URLs use the file stem as their identifier. With `-`, standard input
contains one object per line:

```json
{"id":"one","src":"/music/one.flac"}
{"id":"two","src":"https://host/two.mp3"}
```

Identifiers must be distinct single file names. All input is validated before
analysis starts. `--jobs` defaults to the available processor count and limits
concurrent source loads and passes. Records are written in completion order;
one job processes the input in order.

`--artifacts waveform,beat,key` selects the analyzers to build. `--waveform-fold`
is a positive integer, 1 by default: factor 10 folds ten native waveform columns
into each bucket. `--format json` (default) or `--format binary` selects the
record encoding; one run writes one format, and any other value is a usage
error. `--format binary` requires `--out`: a binary record has no line
delimiter.

Without `--out`, stdout contains one JSON line per record and diagnostics go to
stderr. `--out DIR` writes to a same-directory temporary file and flushes it.
It publishes the file as `<id>.json` (or `<id>.analysis` for binary) without
replacing an occupied path. Conflicts keep the existing file and exit 1. On Unix
without no-replace rename, publication uses a hard link and removes the
temporary name. Cleanup errors can leave an extra temporary hard link to the
completed file.

Complete and incomplete records include `id`, `src`, `status`, `tool_version`,
`decoder_backend`, `fingerprint`, `source`, `coverage`, and `missing`.
Artifact fields include `beat`, `grid`, `grid_unavailable`, `grid_support`,
`key`, and `waveform`. Absent artifacts are null.

Markers and half-open `grid_support.clean_spans` use raw source frames.
The grid uses media seconds. Without a complete drift window,
`grid_support.phase_drift_seconds` is null.

Waveform records include the bucket span and four companded heights per side.
Each `[left, right]` bucket lists low, low_mid, high_mid, and high in order.
At 48 kHz a column spans 64 frames.

Failed records carry `id`, `src`, `status: "failed"` and `error`. Cancelled
records carry `id`, `src` and `status: "cancelled"`.

A binary record is the track's `TrackAnalysis` snapshot exactly as `write_to`
encodes it, with the track identifier as its token; read it with
`TrackAnalysis::try_from(&[u8])`. Nothing else marks an incomplete pass: the
read snapshot is settled, `is_complete()` is false and `missing()` returns the
ranges the JSON record lists as `missing`. A failed or cancelled track writes
no binary file; instead a warning on stderr names its `id`, `src`, `status` and,
for a failure, the `cause`.

SIGINT cancels in-flight tracks, preserves written records and leaves queued
tracks without records.
Exit codes are 0 for complete/incomplete records, 1 for failure or cancellation,
and 2 for invalid input or options.

Default features are `beat-nn-small`, `symphonia` and `fdk-aac`. Alternative beat
features are `beat-nn-full`, `beat-nn-full-int8` and `beat-dsp`. A server build
selects the full model explicitly:

```sh
cargo build -p kithara-analyze --release --no-default-features --features beat-nn-full,symphonia,fdk-aac
```

The beat fingerprint identifies the selected model.

The [kithara-analysis contract](https://github.com/zvuk/kithara/wiki/kithara-analysis)
owns analysis snapshots, fingerprints and terminal outcomes.

## Pop mixing baseline

The native `pop_mixing_matrix` test target runs public WAV controls. It prints
`not run` for the private matrix when `KITHARA_POP_ROOT` is absent. A green
test without private inputs gives no commercial acceptance evidence.

Run the registered analyzer target with the pinned model and decoder.

```sh
just test run --flash=off --net-backend=none --no-default-features --features beat-nn-full,symphonia --narrow='binary_id(=kithara-analyze::pop_mixing_matrix)' --success-output immediate
```

For private runs, add `--profile stress -E 'test(=private_baseline)'`.
For the scoring pass, use `--profile stress -E 'test(=independent_receipts)'`.

Keep the private directory outside Git. Store each delivered rendition as
`<id>.mp3`. Freeze `corpus.json` as an ordered array of entries with these fields.

- `id` is the decimal Zvuk ID as a string. `sha256` is the lowercase digest
  of the delivered MP3. Both must be unique.
- `split` is `dev` or `heldout`. The 48 original IDs use the listening-audited
  `class` value `techno` or `pop`. New recordings use `dance`, `backbeat`,
  `halftime`, `kickless` or `syncopated`. Each new class needs at least four
  recordings and both splits. The additions span 80 through 150 BPM.
- `reference` contains independent `bpm`, nullable `beats_per_bar`, and sorted
  `beats_s`, `downbeats_s`, `backbeats_s` arrays in media seconds. Use null
  for a reference with no provable meter. Never derive labels from CLI output.
- `sections` contains `body_start_s`, `outro_start_s`, nullable
  `first_mix_in_bar` and `last_mix_out_bar`, and `ambiguous_s` as an array
  of half-open time pairs. Times before the body mark the intro.

Select one split with `KITHARA_POP_SPLIT` and a new alphanumeric or hyphenated
run name with `KITHARA_POP_REPORT`. The runner creates
`<run>-<split>.json` once. Freeze settings before the held-out run.
Compare runs only with identical corpus digests and splits.

Include missing files, incomplete records, and unknown meters in track counts.
The false confirmation rate counts only confirmed meters. Count a false
confirmation if the reference has no meter or the bar widths differ.
Also count one if the absolute downbeat p95 is absent or at least half a
reference beat. Count each track once.

Phase errors use the nearest published markers without a fitted offset.
Half and double tempo tags use a relative tolerance of two percent.

Both passes select Symphonia with gapless trimming disabled. The Host uses
120 BPM and a ten-second crossfade.
The report records the queue advance reason and the consumed source marks
relative to the media origin. It samples speed and overlap every 512 frames.
Captured Master PCM uses 48 kHz stereo interleaved little-endian floats in
`<pcm_sha256>.f32le` beside the report. Keep these files private.

Run `independent_receipts` with `KITHARA_POP_BASELINE` set to the baseline
path and `KITHARA_POP_RECEIPTS` set to the path of a private JSON array.
This writes a separate `.scored.json` report without a second render.
Each scoring pass uses only the supplied receipts. For each omitted pair,
it resets PCM to indeterminate and clears the listening ID and clash count.

Each entry names `from`, `to`, `mode` (`next` or `natural`), and the exact
`capture_sha256` from the measured pair. Each element of `windows` contains
`start_bar`, `left_ms`, and `right_ms`. Use the independent phase oracle
to supply signed PCM residuals for both sides in beat order.

Count Host bars from zero. Start at the first bar boundary at or after the
incoming start. Supply all complete non-overlapping four-bar windows up to
the outgoing end, including sparse windows. Empty evidence is indeterminate.

Use a separate `listening_id` and `vocal_clashes` count,
both nullable. A missing listening receipt cannot attest zero clashes.
No baseline result authorizes publication or proves a post-fix improvement.
