# Cancel Policy

Open this guide only when you edit cancellation.

Cancel is a typed propagate-down tree of `Arc<Node>` in
`kithara-platform/common/cancel/`. `CancelToken` is a handle into that tree:

- `Clone` keeps identity and points at the same node.
- `child()` derives a descendant.
- `cancel()` cancels the subtree of that token; epoch and per-fetch cancels are
  valid.
- `is_cancelled()` is one `Acquire` load.
- `cancelled()` is async and `select!`-safe.
- `on_cancel()` is the sync waker seam.

Only two constructors make a fresh tree root instead of deriving from a parent:

- `root()`: the owning master that a subsystem holds and cancels on teardown.
- `never()`: the structurally required never-cancelled sentinel.

`CancelGroup` is the OR-combinator over a set of tokens.

`CancelScope::new(Option<CancelToken>)` is the canonical seam:

- Passed parent -> `token = parent.child()`.
- `None` -> the scope token is a fresh standalone `root()`.

`CancelScope::Drop` is passive. Teardown calls `scope.cancel()` explicitly on
the owner subtree. It never cancels a possibly foreign master implicitly.

Production code cannot hard-code `CancelToken::root()` or `CancelToken::never()`
outside the allowlist enforced by `just lint arch` (`cancel_root_sites`):

- Consumer-crate tops in `kithara-app` and `kithara-ffi`.
- `CancelScope` in `kithara-platform`.
- The `kithara-download` batch `never()` sentinel.
- The `kithara-hls` `wake_signal` latch.

See [kithara-play contracts](https://github.com/zvuk/kithara/wiki/kithara-play)
("Cancel Hierarchy") for the full runtime contract.
