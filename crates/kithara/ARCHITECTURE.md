# kithara - Architecture

How the engine crates fit together. Contracts and invariants of each crate are
on its [wiki page](https://github.com/zvuk/kithara/wiki/kithara).

## Layers

Bytes enter at the bottom; PCM leaves at the top.

| Layer | Crates and dependencies |
| --- | --- |
| Playback | `link` -> `host`, `queue`; `host` -> `play`; `queue` -> `play`; `play` -> `render`, `file`, `hls`; `render` -> `warp`, `effects`, `audio`; `warp` -> `stretch` |
| Decoding | `audio` -> `decode`, `stream`; `decode` -> `stream`, `resampler` |
| Sources | `hls` -> `drm`, `abr`, `download`, `assets`, `stream`; `file` -> `download`, `assets`, `stream` |
| Bytes | `download` -> `net`; `net` -> `storage`; `assets` -> `storage` |
| Foundations | `platform`, `bufpool`, `signal`, `events`, `worker`, `config` |
| Analysis | `analysis` (`waveform`, `beat`); `sync` (beat-matching math) |

## Threads

- **Audio callback** - the `host` output graph pulls each deck's mix. It does
  not allocate or block; commands reach it as timestamped batches
  (`kithara-command`) and apply at an exact frame.
- **Play worker** - one shared worker decodes, resamples, and time-stretches
  every loaded track into its deck's ring buffer.
- **Async runtime** - network downloads and cache writes.

Events (`kithara-events`) report progress, buffering, and variant switches to
the application. They are a side channel and never block the audio path.

## Key Types

| Type | Role |
| --- | --- |
| `Host` | Output session: owns the device and mixes the decks inserted into it |
| `Queue` | A deck that plays a list of tracks, with crossfade and preload |
| `PlayWorker` | Shared worker that produces PCM for every loaded track |
| `ResourceConfig` | One track: source URL or path, cache, network, decoder options |
| `Resource` | Decoded PCM from one source through the `AudioReader` read/seek interface |
| `PoolRegion` | Buffer pools of one application, sharing one byte budget |
| `EventBus` | Typed event stream for observability |
