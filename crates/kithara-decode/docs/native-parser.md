# Native parser preparation

Native parser input uses blocking `Read` semantics. Nonblocking custom inputs
share a `ReaderControl` through decoder configuration and signal it after
publishing availability. Kithara stream readers pass cancellation into their
actual waits. An opaque user `Read` implementation must give its own way to
unblock. Standard `Read` cannot be interrupted externally.

The Symphonia parser (`symphonia::packets::Packets`) amortizes cross-thread
packet coordination with one bounded window. It allows up to `4` packet credits
(active, ready backlog, and in-flight) plus a `64 KiB` read-ahead target
separate from `kithara-bufpool` PCM budgets. Completed packets publish right
away without filling the window. A single valid packet past the byte target
stays admitted in order, and read-ahead halts until capacity returns.

All local-file and in-memory inputs share this owner path. There is no
synchronous bypass, no public tuning knob, and no change to codec, timeline,
gapless-trim, or preroll contracts.

Input readiness and parser operation state remain separate contracts:

- `Decoder::input_state()` (`Idle` / `Busy` / `Retiring` / `Retired`) and `Decoder::release_input()` are the canonical operation-state seam.
- Stale replies during `Retiring` are discarded without restoring `Idle`. Worker teardown completes separately on `Retired`.
- `ReaderControl::notify()` publishes byte availability only. It does not replace parser operation identity or trigger readiness progress.
- `ReaderControl::notify_progress()` and `wait_for_progress()` fire on parser completion or retirement, and on coalesced `Poll` handoffs with backlog and in-flight I/O.

See the [kithara-decode README](../README.md) and
[crate contracts](https://github.com/zvuk/kithara/wiki/kithara-decode).
