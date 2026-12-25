# Rust Shape

Guide for Rust idiom, naming, visibility, file shape, and errors. `AGENTS.md`
keeps only pre-code rules.

## Standard Traits First

Check standard traits before adding named helpers: `From`, `TryFrom`,
`FromStr`, `Display`, `Default`, `Iterator`, `IntoIterator`, `FromIterator`,
`Read`, `Write`. Avoid inherent `to_string`, ad-hoc `from_*`, or custom
builders when a trait fits.

## Reuse Before Building

Prefer maintained libraries over custom code and workspace types over new ones.
Justify new deps in the task, plan, or PR.

## Loop Shape

- Use iterator adapters for filter, map, search, and fold.
- Use `for` for side effects, early exit, ordered steps, or stateful loops.
- Avoid accumulator loops, `for` + `if` + `push`, flag loops, parallel passes,
  and manual `match` forwarding instead of `?`.

```text
let active: Vec<_> = items
    .iter()
    .filter(|item| item.is_active())
    .map(Item::id)
    .collect();
```

## Types And Ownership

- Use newtypes, enums, config, or builders instead of bool flags or loose
  strings. Do not clone only to appease the borrow checker.
- Prefer typed errors and `?`; reserve `match` for domain logic.

```text
let media = parse_media(input)?;
let stream = open_stream(media)?;
let session = Session::new(SessionConfig { timeout, cancel, pools });
```

## Imports And Naming

- Keep `use` at top of file, never inside functions or blocks.
- Prefer short names in bodies; use full paths only to resolve conflicts.
- Choose short standard names (`open`, `new`, `get`, `put`, `read`, `write`,
  `seek`, `stream`, `send`, `recv`).

## Comments And Documentation

- Follow [writing-style.md](writing-style.md) for prose and doc comments.
- Reserve inline `//` for machine markup (`SAFETY:`, `ast-grep-ignore:`,
  `xtask-lint-ignore:`); `comment_hygiene` denies prose comments.
- Put explanations in item `///`, clearer code, or tests. Extract a named helper
  instead of commenting a body block.
- Cap doc blocks at 12 prose lines (fenced examples excluded) and `SAFETY:` at
  4 lines. No banners, separators, or top-of-file blocks.
- Put cross-file rationale on the owning crate wiki page; keep `README.md` as
  an overview pointing to it.

## File Size And Decomposition

- Use standard module paths; add `#[path]` only for nonstandard locations.
- Split large types, `impl` blocks, or subsystems into sibling files under
  `mod.rs`. Keep only declarations and re-exports in `lib.rs` and `mod.rs`.

## Platform Gates And Modules

- Gate platform code once at a module boundary. Do not scatter `target_arch`,
  `target_os`, `target_vendor`, `target_family`, `unix`, or `windows` gates
  over single `use`, `const`, `fn`, `struct`/`impl`, or sibling `mod` items.
- Exception: one isolated helper (<= 25 lines) can keep its gate inline; a
  second gated helper moves both into one platform module.
- Put cohesive platform units in target submodules (`native.rs` / `wasm.rs`, or
  `platform/{native,wasm,apple,android}.rs`) and re-export one surface. Follow
  `crates/kithara-host/src/host/platform/mod.rs`.
- Do not create OS files for 1-2 small helpers (<= 25 lines); group them in a
  crate-level `platform` module or inline `mod platform { ... }`.
- Put tests in one `mod tests` under one gate (`#[cfg(test)] mod tests;` or
  `#[cfg(all(test, not(target_arch = "wasm32")))] mod tests;`). Never stack
  `#[cfg(test)]` with a platform `#[cfg(...)]`.
- Inside mixed `mod tests`, put native items in one inner
  `#[cfg(not(target_arch = "wasm32"))] mod native` without `#[cfg(test)]`.
- Keep platform-varying variants, fields, or arms with their type.

## Visibility And API Surface

- Use `pub(crate)` unless part of a documented public contract; no bare `pub`
  for internal helpers.
- Mark cross-crate public enums and named-field structs `#[non_exhaustive]`
  unless direct construction is required.
- Promote items to `pub` only when intentional, documented, and tested. Reuse
  existing workspace types first.

## Generic Programming

- Prefer standard and `tokio` traits over near-identical custom traits.
- Use generics, traits, and composition instead of duplicate HLS/file types.
- Avoid god traits; keep traits small with clear ownership.

## Errors And Diagnostics

- Make errors typed with resource context; never leak secrets in logs.
- Use structured `tracing` fields (`asset_id`, `url`, `resource`, `variant`,
  `segment_idx`, `bytes`, `attempt`, `timeout_ms`).
- Leave no temporary prints in production.
