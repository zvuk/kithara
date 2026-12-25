# Agent Red Flags

Expands the design red flags in `AGENTS.md` for non-trivial reviews.
`just lint fast` covers mechanical style, visibility, imports, and
suppressions; this guide covers design issues.

## Ownership And State

- Cannot name the canonical owner for state, shared types, or a cross-crate
  contract.
- Adds parallel mutable truth instead of a staged ownership transfer.
- Handles failure with a new fallback, retry, sentinel, or workaround instead
  of fixing the owner. A branch chosen by a sibling failure that recomputes
  the same result is a fallback.
- Adds globals, item-level lazy state, or shared god-maps in library crates.
- Uses `Arc<Mutex<HashMap<_, _>>>`, `Arc<RwLock<_>>`, or `Arc<Atomic*>` before
  naming the owner and ruling out ownership, channels, snapshots, or narrow
  concurrent maps.

## Boundaries

- Lower layer depends on higher layer, or crosses an intra-crate seam without
  owning that contract.
- Platform `cfg`, direct time, sleep, thread wait, random source, direct
  `tokio`, flash toggle, or cancel root leaks outside its seam.
- Platform `#[cfg(...)]` scatters over single items or sibling `mod` lines, or
  tests stack `#[cfg(test)]` with `#[cfg(...)]` (see `docs/guides/rust-shape.md`).
- Creates `native.rs`, `wasm.rs`, or OS files for 1-2 small helpers instead of
  a crate `platform` module or inline seam.
- Surface, protocol, platform, or test helpers leak into shared crates or
  facades; canonical media or error types get duplicated.
- Facade owns smart logic instead of aggregating lower-level owners.

## API, Errors, And Recovery

- Bare `pub`, public fields, constructor sprawl, or public test hooks lack a
  documented contract and tests.
- Errors lose domain context or match substrings; code discards or forwards
  `Result` without domain work.
- Production `unwrap` or `expect` lacks an invariant.
- Retry or degraded-mode terms appear outside the owning component.
- Production logs lack structured context fields.

## Structure And Dependencies

- File, type, `impl`, module, or trait mixes unrelated duties.
- Hot paths allocate in loops, collect only to iterate again, or bypass byte
  or PCM pools (see `docs/guides/performance.md`).
- New dependency replaces a workspace crate or stdlib utility.
