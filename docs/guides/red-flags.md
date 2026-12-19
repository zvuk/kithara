# Agent Red Flags

This guide expands the architectural red flags in `AGENTS.md` for non-trivial
design checks and reviews. `just lint fast` enforces mechanical style,
visibility, import, and suppression gates. This guide covers design issues.

## Ownership And State

- The patch cannot name the canonical owner for state, shared types, or a
  cross-crate contract.
- The patch adds parallel mutable sources of truth instead of a staged ownership
  transfer.
- The patch handles a failure with a new fallback, retry, sentinel, or
  workaround instead of fixing its owner. The code gains one layer per failure.
  Check each new branch: what selects it, and does another path produce the
  same result? A branch selected by a sibling failure that recomputes that
  result is a fallback.
- The patch adds globals, item-level lazy state, or shared mutable god-maps in
  library crates.
- The patch uses `Arc<Mutex<HashMap<_, _>>>`, `Arc<RwLock<_>>`, or `Arc<Atomic*>`
  before naming the owner. It must also explain why ordinary ownership, a
  command channel, a snapshot, or a narrow concurrent map is not enough.

## Boundaries

- A lower layer depends on a higher layer. Or a file crosses an intra-crate
  layer boundary without owning that contract.
- Platform `cfg`, direct time, sleep, thread wait, random source, direct `tokio`,
  flash toggle, or cancel root appears outside its owning seam.
- Platform `#[cfg(...)]` gates scatter over single `use` imports, constants,
  functions, `impl` items, repeated sibling `mod` lines, or a `mod.rs` item
  list. Use one gate per platform submodule instead. Or tests stack
  `#[cfg(test)]` with `#[cfg(...)]` (see `docs/guides/rust-shape.md`).
- A patch creates `native.rs`, `wasm.rs`, or OS files for one or two small
  helpers instead of one crate-level `platform` module or an inline seam.
- Surface, protocol, platform, or test-convenience behavior leaks into a shared
  crate or facade.
- Canonical media types, protocol shapes, or error enums duplicate owner types
  instead of reusing them.
- A facade owns smart behavior instead of aggregating lower-level owners.

## API, Errors, And Recovery

- Bare `pub`, public fields, constructor argument growth, or public test hooks
  appear without a documented contract and tests.
- Errors lose domain context or rely on string or substring matching. Or code
  discards or manually forwards `Result` without domain work.
- `unwrap` or `expect` appears in production code without an explicit invariant.
- Retry or degraded-mode vocabulary appears outside the owner of that behavior.
- Production logs lack structured context fields.

## Structure And Dependencies

- A file, type, `impl`, module, or trait collects unrelated responsibilities
  instead of delegating to focused owners.
- Hot paths allocate in loops, collect only to iterate again, or bypass
  workspace byte or PCM pools (see `docs/guides/performance.md`).
- A new dependency covers a small utility that the workspace or standard library
  already gives.
