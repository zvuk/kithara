<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-decode.svg)](https://crates.io/crates/kithara-decode)
[![docs.rs](https://docs.rs/kithara-decode/badge.svg)](https://docs.rs/kithara-decode)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-decode

Audio decoding library with explicit, typed backend selection. `DecoderFactory` creates `Decoder` instances that convert compressed audio (MP3, AAC, FLAC, WAV, ALAC, …) into pool-backed decoded-audio chunks. A native container parser owns one persistent off-core worker; prepared PCM consumption remains synchronous.

The public surface centres on one trait - `Decoder`. Concrete backends (Symphonia / Apple / Android) implement it directly. Internally, container parsing and frame decoding are split: the `Demuxer` trait owns container framing, the `FrameCodec` trait owns codec decoding, and `ComposedDecoder<D, C, S>` (internal) pairs them with the registered pool schema so backends can be mixed and matched. The factory hides this detail - callers only ever see `Box<dyn Decoder>`.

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
        kithara_decode::DecoderChunkOutcome::Pending(_) => continue,
        kithara_decode::DecoderChunkOutcome::Eof => break,
    }
}
assert!(decoded_samples > 0);
```

For HLS / cross-codec recreate paths, prefer `DecoderFactory::create_from_media_info(reader, &media_info, config)` — it skips probing and uses the carried `MediaInfo` to pick the backend.

## Features

<table>

<tr><th>Feature</th><th>Backend</th><th>Implementation</th><th>Platform</th></tr>

<tr><td><code>symphonia</code></td><td>Symphonia</td><td>Software decoding; all formats</td><td>Cross-platform</td></tr>

<tr><td><code>apple</code></td><td>Apple AudioToolbox</td><td>Hardware-accelerated; fMP4, MPEG-TS AAC, ADTS, MP3, FLAC, CAF</td><td>macOS / iOS</td></tr>

<tr><td><code>android</code></td><td>Android MediaCodec</td><td>Hardware frame decoding with native container readers; PCM WAV uses the RIFF parser and PCM converter to preserve its original sample precision; no runtime backend fallback</td><td>Android</td></tr>

</table>

### Decoded channel layouts

Decoded `AudioSpec::layout` describes PCM output, independently of container channel counts.
Symphonia positioned buffers use WAVE order; supported custom labels are normalized during
sample conversion. Discrete, ambisonic and unrepresentable roles retain their native order
as `ChannelLayout::unspecified(count)`. The FDK adapter reads decoded channel types and
sub-indices and validates its documented WAVE output order, rather than assigning AAC
layouts from channel count.

Apple reads the negotiated AudioConverter output layout, expands native tags/bitmaps to
labels, and requests canonical output order from the converter when required. An unavailable
output layout remains unspecified; source FormatList tags alone establish no output roles.
Android validates the complete output mask/count on every output-format event. Positional
AudioFormat masks follow increasing bit order; index, absent and unsupported role sets remain
unspecified. Malformed declarations are typed errors. Native Android order qualification
requires the device conformance suite; host mapping tests do not establish device support.

WebCodecs AudioData exposes count, rate and sample format without speaker roles. Its output
is explicitly unspecified, including six or eight channels, regardless of container metadata.
This preserves every sample and never infers 5.1 or 7.1 from a count.

Layout is part of live format identity. Same-count changes flow through decoder chunks and
format events; rate-only conversion retains the layout and flushes prior-format PCM before
accepting the next format. PCM offers continue to copy the signal-owned metadata value.

## Integration

`kithara-play` owns the playback worker and effects. Decoder sample-rate conversion is configured
through `kithara-audio` and implemented with `kithara-resampler`; this crate stays a synchronous
decoder over `R: Read + Seek + Send + Sync + 'static` inputs such as `Stream<File<S>>`, `Stream<Hls<S>>`,
cursors, or plain files. Shared `AudioSpec`, `AudioChunkInfo`, `AudioChunk`, frame/sample units, and
pure sample/time math are owned by `kithara-signal`; decoder-specific profiles and errors remain here.

Native parser input uses blocking `Read` semantics. Nonblocking custom inputs share a
`ReaderControl` through decoder configuration and signal it after publishing availability.
Kithara stream readers pass cancellation into their actual waits. An opaque user `Read`
implementation must provide its own way to unblock; standard `Read` cannot be interrupted externally.

### Native Parser Preparation

The Symphonia container parser (`symphonia::packets::Packets`) amortizes cross-thread
packet coordination through one bounded owner-local prepared window: at most `4` packet
credits covering the current active packet, queued ready backlog, and in-flight reads,
plus a `64 KiB` encoded-byte read-ahead target tracked independently from `kithara-bufpool`
PCM budgets. Each completed packet is published immediately without waiting to fill the
window, and a single valid packet whose size crosses the encoded-byte target stays admitted
in order while halting further read-ahead until capacity returns. All local-file and
in-memory inputs share this owner path with no synchronous local or protocol bypass, no
public tuning knob, and unchanged codec, timeline, gapless-trim, and preroll contracts.

Input readiness and parser operation state remain separate contracts:

- `Decoder::input_state()` (`Idle` / `Busy` / `Retiring` / `Retired`) and
  `Decoder::release_input()` are the canonical operation-state seam. Stale replies arriving
  during `Retiring` are discarded without restoring `Idle`, and worker teardown completes
  separately on `Retired`.
- `ReaderControl::notify()` publishes byte availability only and does not replace parser
  operation identity or trigger readiness progress; `ReaderControl::notify_progress()` and
  `wait_for_progress()` fire on actual parser completion/retirement transitions (and
  coalesced `Poll` handoffs when ready backlog coexists with in-flight I/O).

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-decode) for detailed contracts, invariants, and internals.
