# external-sampler-consumer

Public-API probe for `kithara-sampler`. This package MUST stay outside the Kithara workspace.
The caller MUST own retrigger, mix, and the schedule.

## Commands

Run from the repository root.

- `cargo run --manifest-path crates/kithara-sampler/external-sampler-consumer/Cargo.toml`
- `cargo run --manifest-path crates/kithara-sampler/external-sampler-consumer/Cargo.toml --features stream`
- `cargo run --manifest-path crates/kithara-sampler/external-sampler-consumer/Cargo.toml --features dfd`
- `cargo tree -e normal --manifest-path crates/kithara-sampler/external-sampler-consumer/Cargo.toml`

The process MUST print nothing. A mismatch MUST exit nonzero.
The default graph MUST omit `reqwest`, `symphonia`, `rustls`, `kithara-net`, and `kithara-render`.
`Sampler::new` needs no pool. `Sampler::with_drones` takes the caller pool.

## Scenario

- One clip binds three zero-copy slice slots (`Arc::ptr_eq`)
- Model A horizon, exact-frame overlap `[0, 3, 9, 11]`, late refusal, `Refusal::Voices`, cancel/stale, and unbind retirement
- Caller stop, retrigger, and overlap mix `[1, 2, 6, 8, 5, 7, 2, 3]`
- Replacement at frame 9 skips the stopped voice and mixes `[4, 8, 10, 12]`
- Isolated `Adsr` attack `[0.25, 0.5, 0.75, 1.0]`, square `Lfo` gain `0.5`, bypass identity, and low-pass change
- `Command::Release` completes to silence and frees the voice slot
- `DronePad` matches shared `SpectralSustain` 256 FFT half-hop output and removes DC
- DFD attack-head onset, underrun, `Refusal::ReverseDfd`, and optional `stream` `Load` slice playback
- With `stream`, `Load` reads an 8-frame slice and `clip.slice(2..6)` plays `[3, 4, 5, 6]`
- With `dfd`, six replacement receivers exceed retirement capacity. The next receiver resumes playback at the current source frame.
- With `dfd`, a ready 16-frame tail in two packets plays across two render blocks with zero underruns
