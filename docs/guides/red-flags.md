# Agent Red Flags

This expands the architectural red flags in `AGENTS.md` for non-trivial design
checks or reviews. `just lint fast` already enforces mechanical style,
visibility, import, and suppression gates, so this guide focuses on design-level
issues.

## Ownership And State

- The patch cannot name the canonical owner for state, shared types, or a
  cross-crate contract.
- The patch creates parallel mutable sources of truth instead of a staged
  ownership transfer.
- The patch answers a failure with a new fallback, retry, sentinel, or
  workaround path instead of fixing the cause in its owner, so the code gains a
  layer per failure. Ask of each new branch: what selects it, and does another
  path already produce the same result? A branch selected by a sibling's
  failure that recomputes that sibling's result is a fallback.
- The patch introduces globals, item-level lazy state, or shared mutable god-maps
  in library crates.
- The patch uses `Arc<Mutex<HashMap<_, _>>>`, `Arc<RwLock<_>>`, or `Arc<Atomic*>`
  before naming the owner and why ordinary ownership, a command channel, a
  snapshot, or a narrow concurrent map is not enough.

## Boundaries

- A lower layer depends on a higher layer, or a file crosses an intra-crate layer
  boundary without owning that contract.
- Platform-specific `cfg`, direct time, sleep, thread wait, random source, direct
  `tokio`, flash toggle, or cancel root appears outside its owning seam.
- Platform `#[cfg(...)]` gates are scattered over single `use` imports,
  constants, functions, `impl` items, repeated sibling `mod` lines, or a
  `mod.rs` item list instead of one gate per platform submodule, or tests are
  gated with stacked `#[cfg(test)]` plus `#[cfg(...)]` attributes (see
  `docs/guides/rust-shape.md`).
- A patch creates `native.rs` / `wasm.rs` / OS files for one or two small
  helpers instead of one crate-level `platform` module or an inline seam.
- Surface, protocol, platform, or test-convenience behavior leaks into a shared
  crate or facade.
- Canonical media types, protocol-specific shapes, or error enums are duplicated
  instead of reused from the owner.
- A facade starts owning smart behavior instead of aggregating lower-level
  owners.

## API, Errors, And Recovery

- Bare `pub`, public fields, constructor argument growth, or public test hooks
  appear without a documented contract and tests.
- Errors lose domain context, depend on string/substring matching, or `Result`
  is discarded or manually forwarded without domain work.
- `unwrap` or `expect` appears in production code without an explicit invariant.
- Retry or degraded-mode vocabulary appears outside the owner of that behavior.
- Production logs lack structured context fields.

## Structure And Dependencies

- A file, type, `impl`, module, or trait accumulates unrelated responsibilities
  rather than delegating to focused owners.
- Hot paths allocate in loops, collect only to iterate again, or bypass
  workspace byte/PCM pools (see `docs/guides/performance.md`).
- A new dependency is added for a small utility already covered by the workspace
  or standard library.
