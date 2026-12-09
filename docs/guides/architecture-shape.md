# Architecture Shape

Use this for owner graphs, shared state, channels, god objects, and callback
flows.

## Owners

- Every mutable state has one owner.
- Shared handles observe or send commands; they do not become parallel owners.
- `Arc<...>` is not ownership design. It is acceptable only after naming the
  owner and why borrowing, ownership transfer, snapshots, or commands do not fit.
- `Arc<Atomic*>` is a red flag unless it is a tiny cross-thread signal owned by
  one component, with documented semantics and memory ordering.
- Root types coordinate smaller owners; they do not accumulate every map, flag,
  queue, counter, and protocol rule.

File splits are not architecture fixes by themselves. Ownership must move too.

## Flow

Components may talk only to adjacent owners.

```text
A -> B -> C
A <- B <- C
```

Avoid non-adjacent access:

```text
A -> C
C -> A
```

Avoid call spirals where several owners know and mutate each other through
callbacks:

```text
A.foo() -> B.bar() -> C.baz() -> B.daz() -> A.haz()
```

If this appears, look for a missing coordinator, wrong state owner, or state that
should be represented as a typed state machine.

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

- there is one owner of mutable state;
- messages are typed enums;
- queue bounds and backpressure are explicit;
- lifecycle, cancel, drain, and shutdown are owned;
- responses are typed results, snapshots, events, or `oneshot`s.

Avoid channels when they replace a simple function call, create unbounded queues,
let multiple consumers mutate one domain state, or require side-channel atomics to
recover meaning.

## Coupling

- Keep cache, network, orchestration, decode, and playback responsibilities
  separate, and avoid circular dependencies.
- Dependencies point downward toward base abstractions, not back upward into
  higher-level orchestration.
- Facade layers may aggregate components, but must not hide "smart" logic that
  belongs lower in the stack.
- External code must not depend on internal cache layout or a specific HTTP
  client unless that is explicitly part of the contract.

## Boundaries And State Spaces

- Keep surface-specific behavior (browser, Apple, Android, FFI, demo UI) in
  adapter or app layers unless truly shared.
- Keep protocol-specific policy in protocol crates; shared crates own reusable
  stream, storage, decode, playback, and runtime abstractions.
- Treat crate boundaries as architectural seams, not folders; if a change seems
  to belong in two layers, stop and assign one owner.
- Relays forward owner types directly rather than mirroring fields in a
  per-field API, avoiding schema drift and parallel ownership.
- When more than one coordinate or state space exists (such as metadata,
  committed, virtual-reader, or playback-time spaces), add an explicit
  translation boundary instead of passing raw values across spaces.
- Prefer explicit state or session objects over free-floating `pending_*` or
  shadow flags when control flow spans multiple steps or owners.
- Before proposing a large rewrite, check whether a minimal fix or structural
  middle path solves the owned bug without moving the contract.
