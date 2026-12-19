# Rust Shape

Use this guide for Rust idiom, naming, visibility, file shape, and error
quality. `AGENTS.md` keeps only rules that stop a design before code.

## Standard Traits First

Before you add a named helper, check whether a standard trait fits:

- `From`, `TryFrom`, `FromStr`
- `Display`, `Default`
- `Iterator`, `IntoIterator`, `FromIterator`
- `Read`, `Write`

Avoid inherent `to_string`, ad-hoc `from_*`, manual parser APIs, and custom
collection builders when a trait expresses the contract.

## Reuse Before Building

Prefer an established, well-maintained library over a custom implementation.
Prefer an existing workspace type over a new one.
Justify a new dependency in the task, plan, or PR description.

## Loop Shape

- Use iterator adapters for filtering, mapping, searching, and folding.
- Use `for` when the body owns side effects, early exit, ordered protocol steps,
  or stateful coordination.
- Avoid accumulator loops, `for` plus `if` plus `push`, flag loops, parallel
  collection passes, and manual `match` forwarding instead of `?`.

```text
let active: Vec<_> = items
    .iter()
    .filter(|item| item.is_active())
    .map(Item::id)
    .collect();
```

## Types And Ownership

- Carry domain meaning with newtypes, enums, config, or builders instead of bool
  flags, primitive spreads, or loose strings.
- Choose the API ownership boundary on purpose. Do not clone only to satisfy the
  compiler.
- Prefer typed errors and `?`. Use manual `match` for domain work, not
  forwarding.

```text
let media = parse_media(input)?;
let stream = open_stream(media)?;
```

```text
let session = Session::new(SessionConfig {
    timeout,
    cancel,
    pools,
});
```

## Imports And Qualified Paths

- Keep `use` imports at the top of the file. Do not place `use` inside
  functions, methods, or blocks.
- Prefer short readable names in the body over repeated deep qualified paths.
- Use full paths only when they improve readability, for example to resolve a
  name conflict.

## Naming

- Choose the simplest and shortest names that describe the real meaning.
- Prefer standard words such as `open`, `new`, `get`, `put`, `read`, `write`,
  `seek`, `stream`, `send`, and `recv` when they fit.
- Avoid clever or long names that encode implementation history instead of
  meaning.

## Comments And Documentation

- Follow [writing-style.md](writing-style.md) for prose and doc comments.
- Put a comment as a doc comment on its item, or omit it.
- Reserve inline `//` for machine markup: `SAFETY:` on an `unsafe` block,
  `ast-grep-ignore:`, and `xtask-lint-ignore:`. No prose marker exists.
  `comment_hygiene` enforces this.
- Explanations have three valid places: the item `///`, code shape, or a test.
  Prose does not fix unclear code. If logic needs a comment, rename, split, or
  retype it. A comment inside a function body usually means extract a named
  function.
- Keep doc blocks to 12 prose lines or fewer. Longer documents belong in the
  owning crate `README.md`. Lines inside a balanced fenced example do not count.
- Keep `SAFETY:` notes to 4 lines or fewer. Do not add banner comments,
  separator comments, or top-of-file comment blocks.
- Pin invariants with tests, not paragraphs. Tests fail when invariants break;
  paragraphs go stale silently.
- Put only details that neither code shape nor tests can carry on the owning
  crate wiki page. Keep `README.md` as an overview pointing to it.

## File Size And Decomposition

- Use standard Rust module paths or an inline test module. Add `#[path]` only
  when the module needs a nonstandard source location.
- Do not let one `.rs` file grow into a dump of abstractions.
- Extract large types, large `impl` blocks, or distinct subsystems into separate
  files or modules.
- Prefer `mod.rs` plus focused sibling files over one oversized source file.
- Keep only module declarations and re-exports in `lib.rs` and `mod.rs`.

## Platform Gates And Modules

- Gate platform code once, at a module boundary. Do not scatter
  `#[cfg(target_arch = ...)]`, `target_os`, `target_vendor`, `target_family`,
  `unix`, or `windows` over single `use` imports, `const`s, functions,
  `struct`/`impl` items, or repeated sibling `mod` declarations.
- Exception: one isolated short helper (about 25 lines or fewer) can keep its
  gate inline next to its caller if a split creates a micro-file. A second gated
  helper in the same file moves both into one platform module.
- Put cohesive, non-trivial platform units in one submodule per target
  (`native.rs` / `wasm.rs`, or `platform/{native,wasm,apple,android}.rs`). The
  parent declares each submodule under one gate and re-exports one uniform
  surface, so callers import one name without `cfg`. Follow
  `crates/kithara-host/src/host/platform/mod.rs`.
- Do not create `native.rs` / `wasm.rs` / OS files for one or two small helpers
  of about 25 lines or fewer. Group small helpers in one crate-level `platform`
  module, or keep one inline helper in `mod platform { ... }` gated once per
  target. Extract target files only for cohesive platform units or repeated gates
  in `mod.rs` / `lib.rs`.
- Group all tests of a file or module into one `mod tests` under one gate:
  `#[cfg(test)] mod tests;`, or
  `#[cfg(all(test, not(target_arch = "wasm32")))] mod tests;` when the whole
  module is platform-only. Test-code exclusion reads `all(test, ...)` as
  test-only.
- Never stack `#[cfg(test)]` and a platform `#[cfg(...)]` on one item. Fuse
  them into `#[cfg(all(test, ...))]`.
- Inside a mixed `mod tests`, put native-only tests, constants, and helpers in
  one inner `#[cfg(not(target_arch = "wasm32"))] mod native`, without redundant
  `#[cfg(test)]` on it or its items.
- Keep a `cfg` variant, field, or match arm on a type whose shape differs per
  platform with that type. Extract it only when the gated items form one
  cohesive platform unit.

## Visibility And API Surface

- Make new items `pub(crate)` unless they belong to a documented public
  contract. Do not use bare `pub` for internal helpers.
- Mark public enums and public named-field structs exposed across crate
  boundaries as `#[non_exhaustive]`. Small, stable exceptions are allowed when
  extension is unlikely and direct construction is part of the contract.
- Before you promote an item to `pub`, check that it is intentional, documented,
  and tested.
- Before you add a new shared type, search the workspace and reuse an existing
  canonical type if possible.

## Generic Programming

- Prefer standard and `tokio` abstractions over near-identical custom traits.
- Extend behavior with type parameters, traits, and composition instead of
  copy-paste specialization. Do not create near-duplicate HLS and file types
  when generics fit.
- Avoid large "god traits". Prefer smaller traits with clear ownership.

## Errors And Diagnostics

- Make errors typed and include context about what failed and on which resource.
- Write useful logs that never leak secrets.
- Use `tracing` fields for context such as `asset_id`, `url`, `resource`,
  `variant`, `segment_idx`, `bytes`, `attempt`, or `timeout_ms`.
- Do not leave temporary prints in production code.
