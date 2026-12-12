# Rust Shape

Use this for Rust idiom, naming, visibility, file shape, and error
quality. `AGENTS.md` keeps only the rules that stop a design before code.

## Standard Traits First

Before adding a named helper, check whether the shape belongs to a standard trait:

- `From`, `TryFrom`, `FromStr`
- `Display`, `Default`
- `Iterator`, `IntoIterator`, `FromIterator`
- `Read`, `Write`

Avoid inherent `to_string`, ad-hoc `from_*`, manual parser APIs, and custom
collection builders when the trait expresses the contract.

## Reuse Before Building

Prefer an established, well-maintained library over a custom implementation, and
prefer an existing workspace type over a new one. Justify a new dependency in the
task, plan, or PR description.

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
- Choose the API ownership boundary deliberately. Do not clone only to satisfy the
  compiler.
- Prefer typed errors and `?`; manual `match` is for domain work, not forwarding.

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
- Full paths are acceptable only when they clearly improve readability, such as
  resolving a name conflict.

## Naming

- Choose the simplest and shortest names that still describe the real meaning.
- Prefer standard, obvious words such as `open`, `new`, `get`, `put`, `read`,
  `write`, `seek`, `stream`, `send`, and `recv` when they fit.
- Avoid clever or overly long names that encode implementation history instead
  of meaning.

## Comments And Documentation

- A comment lives as a doc comment on the item it documents, or it does not
  live. Inline `//` is reserved for machine markup: `SAFETY:` on an `unsafe`
  block, and the `ast-grep-ignore:` / `xtask-lint-ignore:` directives. There is
  no prose marker, because a prose marker only labels the comment it should have
  removed. `comment_hygiene` enforces this.
- So an explanation has three honest destinations and no fourth: the item's
  `///`, the shape of the code, or a test. Prose does not fix unclear code - if
  a comment is needed to follow the logic, rename, split, or retype until it is
  not, and a comment inside a function body almost always means the body wanted
  a named function.
- Documentation earns its place by being dense. A doc block runs to a dozen
  lines of prose at most; past that it is a document, and a document belongs
  in the owning crate `README.md`. Lines inside a balanced fenced example do
  not count toward that dozen. A `SAFETY:` note is machine markup and stays
  within four lines. No banner or separator comments, and no comment block at
  the top of a file.
- An invariant is pinned by a test, not by a paragraph: a test fails when the
  invariant breaks, and a paragraph silently starts lying. Only what neither the
  code shape nor a test can carry belongs in the owning crate wiki page, and
  `README.md` stays an overview that points to it.

## File Size And Decomposition

- Use Rust's standard module paths or an inline test module. Add `#[path]` only
  when the module actually needs a nonstandard source location.
- Do not let a single `.rs` file grow into a dump of abstractions.
- Extract large types, big `impl` blocks, or distinct subsystems into their own
  files or modules.
- Prefer `mod.rs` plus focused sibling files over one oversized source file.
- `lib.rs` and `mod.rs` contain only module declarations and re-exports.

## Platform Gates And Modules

- Gate platform code once, at a module boundary. Do not scatter
  `#[cfg(target_arch = ...)]`, `target_os`, `target_vendor`, `target_family`,
  `unix`, or `windows` over individual `use` imports, `const`s, functions,
  `struct`/`impl` items, or repeated sibling `mod` declarations.
- Exception: a single isolated short helper (about 25 lines or fewer) may keep
  its own gate inline, next to its caller, when a module or file split would
  only create a micro-file. A second gated helper in the same file means the
  helpers belong in one platform module.
- Put a cohesive, non-trivial platform unit in a submodule per target
  (`native.rs` / `wasm.rs`, or `platform/{native,wasm,apple,android}.rs`). The
  parent declares each submodule under one gate and re-exports one uniform
  surface, so callers import a single name with no `cfg`. Follow
  `crates/kithara-host/src/host/platform/mod.rs`.
- Do not fragment the tree: never create `native.rs` / `wasm.rs` / OS files
  for one or two small functions or helpers of about 25 lines or fewer. Group
  small platform helpers of a crate or subsystem into one crate-level
  `platform` module, or keep a single isolated helper inline, in an inline
  `mod platform { ... }` gated once per target. Extract target files only for
  cohesive platform units or for repeated gates in a `mod.rs` / `lib.rs`.
- Group every test of a file or module into one `mod tests` behind a
  single-line gate: `#[cfg(test)] mod tests;`, or
  `#[cfg(all(test, not(target_arch = "wasm32")))] mod tests;` when the whole
  module is platform-only. The test-code exclusion reads `all(test, ...)` as
  test-only, so the fused form is the idiomatic one.
- Never stack `#[cfg(test)]` and a platform `#[cfg(...)]` as two attributes on
  one item; fuse them into one `#[cfg(all(test, ...))]`.
- Inside a mixed `mod tests`, put native-only tests, constants, and helpers in
  one inner `#[cfg(not(target_arch = "wasm32"))] mod native`, with no
  redundant `#[cfg(test)]` on it or its items.
- A `cfg` variant, field, or match arm of a type whose shape differs per
  platform stays with that type; extract it only when the gated items form one
  cohesive platform unit.

## Visibility And API Surface

- New items are `pub(crate)` unless they are part of a documented public
  contract. Do not use bare `pub` for internal helpers.
- Public enums and public named-field structs exposed across crate boundaries
  are `#[non_exhaustive]`. Small, obviously stable exceptions are allowed when
  extension is unlikely and direct construction is part of the contract.
- When promoting an item to `pub`, verify that it is intentional, documented,
  and covered by tests.
- Before introducing a new shared type, search the workspace and reuse an
  existing canonical type when possible.

## Generic Programming

- Prefer standard and `tokio` abstractions when they fit instead of inventing
  near-identical custom traits.
- Extend behavior through type parameters, traits, and composition instead of
  copy-paste specialization. Do not create near-duplicate HLS and file types
  when the difference can be expressed generically.
- Avoid large "god traits". Prefer several smaller traits with clearer
  ownership.

## Errors And Diagnostics

- Errors are typed and carry context about what failed and on which resource.
- Logs are useful and never leak secrets.
- Use `tracing` fields for context such as `asset_id`, `url`, `resource`,
  `variant`, `segment_idx`, `bytes`, `attempt`, or `timeout_ms`.
- Do not leave temporary prints in production code.
