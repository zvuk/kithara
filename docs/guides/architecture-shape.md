# Architecture Shape

Guide for owner graphs, shared state, channels, god objects, and callbacks.

## Owners

- Give each mutable state one owner; shared handles only observe or send
  commands.
- Use `Arc<...>` only after naming the owner and ruling out borrowing,
  transfer, snapshots, or commands.
- Treat `Arc<Atomic*>` as a red flag outside a small owned cross-thread signal
  with documented memory ordering.
- Root types coordinate smaller owners; they do not collect every map, flag,
  queue, counter, and rule. File splits alone do not move ownership.

## Flow

Components talk only to adjacent owners (`A -> B -> C`, `A <- B <- C`). Avoid
jumps (`A -> C`, `C -> A`) and call spirals:

```text
A.foo() -> B.bar() -> C.baz() -> B.daz() -> A.haz()
```

When this appears, add a coordinator, move state to one owner, or use a typed
state machine.

## Channels

Good channels enforce one owner:

```text
A --command--> B owner --command--> C
A <--event/snapshot-- B <--result-- C
```

Bad channels hide async spirals (`A -> B -> C -> B -> A` plus `Arc<Atomic*>`
flags).

- Use channels when one owner holds state, messages are typed enums, and
  bounds and backpressure are explicit. Lifecycle needs an owner, and replies
  must be typed results, snapshots, events, or `oneshot`s.
- Avoid channels that replace a simple call, stay unbounded, share mutable
  state across consumers, or rely on side atomics.

## Coupling

- Keep cache, network, orchestration, decode, and playback separate; avoid
  cycles. Point dependencies downward toward base layers.
- Facades aggregate components; do not hide lower-layer logic in them.
- External code must not rely on internal cache layout or a specific HTTP
  client unless part of the contract.

## Boundaries And State Spaces

- Keep browser, Apple, Android, FFI, and demo UI code in adapter or app layers.
- Keep protocol policy in protocol crates; keep reusable stream, storage,
  decode, playback, and runtime types in shared crates.
- Treat crate boundaries as seams; assign one owner before editing two layers.
- Relays forward owner types directly instead of mirroring fields per method.
- Add explicit translation boundaries between coordinate spaces (metadata,
  committed, virtual-reader, playback-time).
- Prefer typed state or session objects over loose `pending_*` flags.
- Check for a minimal fix before proposing a large rewrite.
