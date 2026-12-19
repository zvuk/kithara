<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-decode.svg)](https://crates.io/crates/kithara-decode)
[![docs.rs](https://docs.rs/kithara-decode/badge.svg)](https://docs.rs/kithara-decode)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-decode

Audio decoding library with explicit, typed backend selection. `DecoderFactory` creates `Decoder` instances that convert compressed audio (MP3, AAC, FLAC, WAV, ALAC, ...) into pool-backed decoded-audio chunks. A native container parser owns one persistent off-core worker; prepared PCM consumption remains synchronous.

The public surface centres on one trait - `Decoder`. Concrete backends (Symphonia / Apple / Android) implement it directly. Internally, `Demuxer` owns container framing and `FrameCodec` owns codec decoding. `ComposedDecoder<D, C, S>` (internal) pairs them with the pool schema for mixing backends. The factory hides this detail - callers only ever see `Box<dyn Decoder>`.

## Usage

```rust
use std::io::Cursor;
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_decode::{DecoderBackend, DecoderConfig, DecoderFactory};

#[derive(Pool)]
pub struct AppPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}
let mut wav_bytes = Vec::from(*b"RIFF\x24\x01\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\0\x01\0\0");
wav_bytes.resize(44 + 64 * 4, 0);

let pool_config = || PoolConfig::builder().max_buffers(32).build();
let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024))
    .bytes(pool_config())
    .samples(pool_config())
    .build()
    .expect("pool fits");
let reader = Cursor::new(wav_bytes);
let config: DecoderConfig<kithara_resampler::NoResamplerBackend, _> = DecoderConfig::builder()
    .backend(DecoderBackend::Symphonia)
    .pools(pools)
    .build();
let mut decoder = DecoderFactory::create_with_probe(reader, Some("wav"), config).expect("valid WAV");

let spec = decoder.spec(); // sample_rate, channels
assert_eq!(spec.channels(), 2);
let mut decoded_samples = 0usize;
loop {
    match decoder.next_chunk().expect("decoded chunk") {
        kithara_decode::DecoderChunkOutcome::Chunk(chunk) => decoded_samples += chunk.samples.len(),
        kithara_decode::DecoderChunkOutcome::Advanced | kithara_decode::DecoderChunkOutcome::Pending(_) => continue,
        kithara_decode::DecoderChunkOutcome::Eof => break,
    }
}
assert!(decoded_samples > 0);
```

For HLS / cross-codec recreate paths, prefer `DecoderFactory::create_from_media_info(reader, &media_info, config)` - it skips probing and uses the carried `MediaInfo` to pick the backend.

## Features

<table>

<tr><th>Feature</th><th>Backend</th><th>Implementation</th><th>Platform</th></tr>

<tr><td><code>symphonia</code></td><td>Symphonia</td><td>Software decoding; all formats</td><td>Cross-platform</td></tr>

<tr><td><code>apple</code></td><td>Apple AudioToolbox</td><td>Hardware-accelerated; fMP4, MPEG-TS AAC, ADTS, MP3, FLAC, CAF</td><td>macOS / iOS</td></tr>

<tr><td><code>android</code></td><td>Android MediaCodec</td><td>Hardware frame decoding with native container readers. PCM WAV uses the RIFF parser and PCM converter to preserve original precision; no runtime fallback.</td><td>Android</td></tr>

</table>

### Decoded channel layouts

`AudioSpec::layout` describes PCM, independently of container counts. Symphonia uses
WAVE order and normalizes custom labels during conversion. Discrete, ambisonic or
unrepresentable roles retain native order as `ChannelLayout::unspecified(count)`.
FDK reads actual decoded types/sub-indices and validates WAVE output order.

Apple queries negotiated AudioConverter labels, expands tags/bitmaps and requests
canonical order. Unavailable layouts stay unspecified; FormatList source tags
establish no PCM roles. Android validates output mask/count on every format event:
positional masks follow AudioFormat bit order. FLAC retains its defined mono/stereo
assignments when the output mask is absent; other absent, index or unsupported
roles stay unspecified. Malformed declarations are typed errors; native order
requires device conformance. Host mapping tests do not qualify device support.

WebCodecs AudioData has count/rate/format without roles, so writes unspecified
layouts even for six/eight channels, without guessing from counts or containers.

Same-count layout changes are format changes. Rate-only SRC retains layout and
flushes prior-format PCM before the next format. PCM offers copy signal-owned metadata.

## Integration

`kithara-play` owns the playback worker and effects. `kithara-audio` configures
sample-rate conversion and `kithara-resampler` implements it. This crate stays a
synchronous decoder over `R: Read + Seek + Send + Sync + 'static` inputs such as
`Stream<File<S>>`, `Stream<Hls<S>>`, cursors, or files. Shared `AudioSpec`, `AudioChunkInfo`, `AudioChunk`, frame/sample units, and
pure sample/time math are owned by `kithara-signal`; decoder-specific profiles and errors remain here.

Native parser input uses blocking `Read` semantics. Nonblocking custom inputs share a
`ReaderControl` through decoder configuration and signal it after publishing availability.
Kithara stream readers pass cancellation into their actual waits. An opaque user `Read`
implementation must give its own way to unblock; standard `Read` cannot be interrupted externally.

### Native Parser Preparation

The Symphonia parser (`symphonia::packets::Packets`) amortizes cross-thread
packet coordination with one bounded window. It allows up to `4` packet credits
(active, ready backlog, and in-flight) plus a `64 KiB` read-ahead target
separate from `kithara-bufpool` PCM budgets. Completed packets publish right
away without filling the window. A single valid packet past the byte target
stays admitted in order, halting read-ahead until capacity returns.

All local-file and in-memory inputs share this owner path. There is no
synchronous bypass, no public tuning knob, and no change to codec, timeline,
gapless-trim, or preroll contracts.

Input readiness and parser operation state remain separate contracts:

- `Decoder::input_state()` (`Idle` / `Busy` / `Retiring` / `Retired`) and
  `Decoder::release_input()` are the canonical operation-state seam. Stale replies arriving
  during `Retiring` are discarded without restoring `Idle`, and worker teardown completes
  separately on `Retired`.
- `ReaderControl::notify()` publishes byte availability only. It does not
  replace parser operation identity or trigger readiness progress.
  `ReaderControl::notify_progress()` and `wait_for_progress()` fire on parser
  completion or retirement, and coalesced `Poll` handoffs with backlog and
  in-flight I/O.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-decode) for detailed contracts, invariants, and internals.
