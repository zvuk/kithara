# Architecture Shape

Use this guide for owner graphs, shared state, channels, god objects, and
callback flows.

## Owners

- Give every mutable state one owner.
- Shared handles observe or send commands. They do not become parallel owners.
- `Arc<...>` is not ownership design. Use it only after you name the owner and
  explain why borrowing, transfer, snapshots, or commands do not fit.
- Treat `Arc<Atomic*>` as a red flag unless it is a small cross-thread signal.
  One component must own it, with documented semantics and memory ordering.
- Root types coordinate smaller owners. They do not collect every map, flag,
  queue, counter, and protocol rule.

File splits alone do not fix architecture. Ownership must move too.

## Flow

Components can talk only to adjacent owners:

```text
A -> B -> C
A <- B <- C
```

Avoid non-adjacent access:

```text
A -> C
C -> A
```

Avoid call spirals where owners know and mutate each other through callbacks:

```text
A.foo() -> B.bar() -> C.baz() -> B.daz() -> A.haz()
```

If this shape appears, look for a missing coordinator or a wrong state owner.
The state can also belong in a typed state machine.

## Channels

Channels do not bypass ownership rules. A good channel creates one state owner:

```text
A --command--> B owner --command--> C
A <--event/snapshot-- B <--result-- C
```

A bad channel hides an async call spiral:

```text
A sends to B
B sends to C
C sends to B
B sends to A
plus Arc<Atomic*> side flags
```

Use channels when:

- One owner holds mutable state.
- Messages are typed enums.
- Queue bounds and backpressure are explicit.
- Lifecycle, cancel, drain, and shutdown have an owner.
- Responses are typed results, snapshots, events, or `oneshot`s.

Avoid channels when they:

- Replace a simple function call.
- Create unbounded queues.
- Let more than one consumer mutate one domain state.
- Need side-channel atomics to recover meaning.

## Coupling

- Keep cache, network, orchestration, decode, and playback separate. Avoid
  circular dependencies.
- Point dependencies downward toward base abstractions, not upward into
  orchestration.
- Facade layers can aggregate components, but must not hide smart logic that
  belongs lower in the stack.
- External code must not depend on internal cache layout or a specific HTTP
  client unless the contract says so.

## Boundaries And State Spaces

- Keep surface behavior (browser, Apple, Android, FFI, demo UI) in adapter or
  app layers unless truly shared.
- Keep protocol policy in protocol crates. Shared crates own reusable stream,
  storage, decode, playback, and runtime abstractions.
- Treat crate boundaries as architectural seams, not folders. If a change fits
  two layers, stop and assign one owner.
- Relays forward owner types directly instead of mirroring fields per method.
  This stops schema drift and parallel ownership.
- If more than one coordinate or state space exists (metadata, committed,
  virtual-reader, or playback-time), add an explicit translation boundary. Do
  not pass raw values across spaces.
- Prefer explicit state or session objects over loose `pending_*` or shadow
  flags when control flow spans more than one step or owner.
- Before proposing a large rewrite, check whether a minimal fix or structural
  middle path solves the bug without moving the contract.
