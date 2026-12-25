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

## Scenario

- One clip binds three zero-copy slice slots (`Arc::ptr_eq`)
- Model A horizon, exact-frame overlap `[0, 3, 9, 11]`, late refusal, `Refusal::Voices`, cancel/stale, and unbind retirement
- Per-voice `Adsr`, `Command::Release`, `VoiceFilter::svf`, `Lfo`, `ModRoute`, `DronePad`, and `Command::Scrub`
- DFD attack-head onset, underrun, `Refusal::ReverseDfd`, and optional `stream` `Load`/`DfdLoad`
- With `dfd`, six replacement receivers exceed retirement capacity. The next receiver resumes playback at the current source frame.
