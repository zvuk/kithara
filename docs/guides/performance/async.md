# Async & concurrency

*Tiers: hot = audio/decode/resampler/stretch/beat/bufpool; warm = stream/hls/file/net/storage/assets/abr/drm/queue/events/play; cold = platform/app/apple/ffi/encode.*

## Async & concurrency

**Lock guard held across `.await`**

```rust,no_run
# use kithara_platform::sync::Mutex;
# struct State { url: String }
# struct Client { state: Mutex<State> }
# async fn fetch(_: &str) {}
# impl Client {
# async fn demo(&self) {
// bad: parking_lot guard alive at the await point -> blocks tasks, deadlock risk
let g = self.state.lock();
fetch(&g.url).await;
# drop(g);
// good: clone out under the sync guard, drop it, then await
let url = { self.state.lock().url.clone() };
fetch(&url).await;
# }
# }
```

*tier: warm | detector: clippy `await_holding_lock` + devtools `await_under_guard` | already-enforced*

**Blocking / heavy CPU in an async context** (same concern as `L1`)

```rust,no_run
# use kithara_platform::tokio::task::spawn_blocking;
# struct Src;
# struct Decoder;
# impl Decoder { fn open(_: Src) -> Self { Self } }
# fn decode_whole_file(_: &Src) -> Vec<f32> { Vec::new() }
# struct Runner { src: Src }
# impl Runner {
// bad: decode/CPU or a blocking syscall on a tokio worker stalls the reactor
async fn run(&self) { let pcm = decode_whole_file(&self.src); let _ = pcm; }
# }
# async fn good(src: Src) -> Result<(), Box<dyn std::error::Error>> {
// good: long-lived decode on an owned RT thread; one-shot blocking via bounded spawn_blocking
let decoder = spawn_blocking(move || Decoder::open(src)).await?;
# let _ = decoder;
# Ok(())
# }
```

*tier: hot | detector: enforced ast-grep `arch.no-raw-no-block` + rtsan-async lane | already-enforced*

**Lock scope wider than the critical section**

```rust,no_run
# use std::collections::HashMap;
# use kithara_platform::sync::Mutex;
# fn do_unrelated_work() {}
# struct Cache { map: Mutex<HashMap<u32, u32>> }
# impl Cache {
# fn demo(&self, k: u32) {
// bad: guard held through unrelated work
let g = self.map.lock();
let v = g.get(&k).copied();
do_unrelated_work();          // still locked
# drop(g);
// good: scope the guard to just the access
let v = { self.map.lock().get(&k).copied() };
do_unrelated_work();
# let _ = v;
# }
# }
```

*tier: warm | detector: clippy `significant_drop_tightening` (enabled) | preventive*

**Sequential await of independent futures**

```rust,no_run
# use kithara_platform::tokio::try_join;
# async fn load_key(_: &str) -> Result<u32, ()> { Ok(1) }
# async fn load_seg(_: &str) -> Result<u32, ()> { Ok(2) }
# async fn demo(u1: &str, u2: &str) -> Result<(), ()> {
// bad: independent fetches serialized
let key = load_key(u1).await?;
let seg = load_seg(u2).await?;
// good: run concurrently, short-circuit on first error (HLS playlist/key loads)
let (key, seg) = try_join!(load_key(u1), load_seg(u2))?;   // or try_join_all(futs)
# let _ = (key, seg);
# Ok(())
# }
```

*tier: warm | detector: ast-grep `idioms.join-of-join-alls` (narrow) / manual | already-enforced*

**Write-lock where a read-lock suffices**

```rust
# use kithara_platform::sync::RwLock;
# let state = RwLock::new(vec![1_u8, 2, 3]);
// bad
let n = state.write().len();
// good
let n = state.read().len();
# assert_eq!(n, 3);
```

*tier: warm | detector: clippy `readonly_write_lock` (default warn) | preventive*

**`Mutex<bool>`/`Mutex<int>` for a lone flag**

```rust
# use kithara_platform::sync::{Mutex, atomic::AtomicBool};
# struct Bad {
// bad: control flag behind a mutex
inserted: Mutex<bool>,
# }
# struct Good {
// good: atomic when the flag stands alone (not coupled with other guarded state)
inserted: AtomicBool,   // store(Release) / load(Acquire)
# }
```

*tier: cold | detector: opt-in `just lint audit-clippy` (`mutex_atomic`) | present in kithara (kithara-ffi `item.rs`)*

## Async/tokio deep

**Blocking syscalls / heavy CPU on the async worker** (anchor; E2 folds here)

```rust,no_run
# use kithara_platform::tokio::task::spawn_blocking;
# #[derive(Clone, Copy)] struct Src;
# fn decode_track(_: Src) -> Vec<f32> { Vec::new() }
# fn build_decoder(_: Src) -> () {}
# async fn demo(src: Src) -> Result<(), Box<dyn std::error::Error>> {
// bad: heavy CPU pinned on the shared runtime
tokio::spawn(async move { let pcm = decode_track(src); let _ = pcm; });
// good: decode/resample on an owned RT thread; bound one-shot blocking in spawn_blocking
let decoder = spawn_blocking(move || build_decoder(src)).await?;
// the produce/decode loop lives on the dedicated core, never a tokio worker
# let _ = decoder;
# Ok(())
# }
```

*tier: hot | detector: enforced ast-grep `arch.no-raw-no-block` + rtsan-async + poll-budget census | already-enforced*

**Unbounded try_recv drain starving siblings**

```rust,no_run
# use kithara_platform::tokio::sync::mpsc;
# fn heavy(_: u32) {}
# struct Peer { eviction_rx: mpsc::Receiver<u32> }
# impl Peer {
# fn evict(&mut self, _: u32) {}
# fn demo(&mut self, rx: &mut mpsc::Receiver<u32>) {
// bad: unbounded drain hogs the worker
while let Ok(x) = rx.try_recv() { heavy(x); }
// good: bound to control-plane volume, keep the body trivial (kithara-hls peer eviction)
while let Ok(key) = self.eviction_rx.try_recv() { self.evict(key); }
# }
# }
```

*tier: warm | detector: no_block poll-budget census (partial) / manual | present in kithara (bounded, low-risk)*

**Oversized future state (large values across `.await`)**

```rust,no_run
# struct Bytes;
# struct Sink<T>(std::marker::PhantomData<T>);
# impl<T> Sink<T> { async fn send(&self, _: T) {} }
# mod bad {
# use super::Sink;
# struct S { sink: Sink<Vec<f32>> }
# impl S {
// bad: owned buffer captured across await bloats the future
async fn push(&self, buf: Vec<f32>) { self.sink.send(buf).await; }
# }
# }
# mod good {
# use super::{Bytes, Sink};
# struct S { sink: Sink<Bytes> }
# impl S {
// good: pass a cheap handle; move big buffers into spawn_blocking closures, not futures
async fn push(&self, buf: Bytes) { self.sink.send(buf).await; }
# }
# }
# fn main() {}
```

Drop large locals before the first await; `Box::pin` only at spawn/recursion boundaries.
*tier: hot | detector: opt-in `just lint audit-clippy` (`large_futures`) | preventive*

**`select!` loop recreating stateful futures each turn**

```rust,no_run
# use kithara_platform::{time::{Duration, sleep}, tokio::{select, sync::mpsc}};
# use tokio::time::interval;
# fn tick() {}
# fn on(_: Option<u32>) {}
# async fn bad(dt: Duration, rx: &mut mpsc::Receiver<u32>) {
// bad: fresh sleep()/future rebuilt every turn loses timer state
loop { select! { _ = sleep(dt) => tick(), m = rx.recv() => on(m) } }
# }
# async fn good(dt: Duration, rx: &mut mpsc::Receiver<u32>) {
// good: hoist with interval/tokio::pin!, add biased where fairness is wasted
let mut ticks = interval(dt);
loop { select! { biased; _ = ticks.tick() => tick(), m = rx.recv() => on(m) } }
# }
```

Keep only cancel-safe ops in `select!`.
*tier: warm | detector: manual | preventive (discipline already followed: kithara-hls `peer.rs` biased + hoisted arms)*

**`tokio::spawn` per tiny item in a loop**

```rust,no_run
# use kithara_platform::tokio::sync::mpsc;
# fn tiny(_: u32) {}
# async fn demo(items: Vec<u32>, rx: &mut mpsc::Receiver<u32>, mut buf: Vec<u32>) {
// bad: one task per micro-CPU item
for x in items { tokio::spawn(async move { tiny(x) }); }
// good: one long-lived worker fed by bounded mpsc; batch with recv_many
let n = rx.recv_many(&mut buf, 32).await;   // one wakeup drains up to 32
for x in buf.drain(..n) { tiny(x); }
# }
```

One spawn per network fetch stays fine - that is bounded IO concurrency, not per-item CPU.
*tier: warm | detector: ast-grep `arch.no-raw-tokio-task` (routes spawns, doesn't detect per-item) / manual | preventive*

**Unbounded channel without backpressure** (L11 folds here)

```rust,no_run
# use kithara_platform::tokio::sync::mpsc;
# struct ResourceKey;
# let cap = 16;
// bad: unbounded producer, no backpressure
let (tx, rx) = mpsc::unbounded_channel::<ResourceKey>();
# let _ = (tx, rx);
// good: bounded to the buffering target -> send().await throttles the producer
let (tx, rx) = mpsc::channel::<ResourceKey>(cap);
// pick by intent: watch=latest-state, mpsc=queue, oneshot=RPC reply, broadcast=fan-out
# let _ = (tx, rx);
```

Reserve `unbounded_channel` for provably rate-limited producers and justify it in a comment; at the RT edge use a fixed-capacity SPSC ring.
*tier: warm | detector: manual (backlog `unbounded_channel(` census) | present in kithara (kithara-hls `stream/hls.rs`, kithara-download `downloader.rs` - control-plane, uncommented)*

**`tokio::sync::Mutex` for plain data** (across-await half is E1)

```rust
# struct State;
# struct Bad {
// bad: async mutex guarding plain data, or a std guard held across await
data: tokio::sync::Mutex<State>,
# }
# struct Good {
// good: sync platform mutex, lock-mutate-drop before any await
data: kithara_platform::sync::Mutex<State>,   // async mutex only if the section spans .await
# }
```

*tier: warm | detector: clippy `await_holding_lock` + devtools `await_under_guard` | already-enforced*

**Thin async wrapper (needless state machine)**

```rust,no_run
# use std::future::Future;
# struct Inner;
# impl Inner { async fn get(&self, _: u32) -> u32 { 0 } }
# type K = u32;
# type V = u32;
# mod bad {
# use super::{Inner, K, V};
# struct S { inner: Inner }
# impl S {
// bad: fresh async state machine wrapping a single await
async fn get(&self, k: K) -> V { self.inner.get(k).await }
# }
# }
# mod good {
# use std::future::Future;
# use super::{Inner, K, V};
# struct S { inner: Inner }
# impl S {
// good: forward the callee's future (std::future::ready() for constants)
fn get(&self, k: K) -> impl Future<Output = V> + '_ { self.inner.get(k) }
# }
# }
# fn main() {}
```

*tier: cold | detector: enforced ast-grep `rust.no-thin-async-wrapper` | already-enforced*

**Watch-for (absent in kithara, no example):**

- **`buffer_unordered`/`FuturesUnordered` with a heavy consumer body** - a fat `for_each` serializes in-flight IO; spawn real tasks (`JoinSet` + permits), keep the body trivial. *tier: warm | detector: none | preventive*
- **`#[instrument]` on per-poll / per-chunk fns** - span setup on every call; instrument at task/segment granularity with `skip_all`, use counters for rates. *tier: warm | detector: none | preventive*
- **`Runtime::new().block_on(...)` per call** - rebuilds the runtime each time; hold one long-lived `Handle` and block only at the true FFI boundary (kithara uses a shared `FFI_RUNTIME`). *tier: cold | detector: none | preventive*
- **`span.enter()` held across `.await`** - corrupts trace nesting; use `.instrument(span)` on the future. *tier: warm | detector: none | preventive*
- **`block_in_place` as a default blocking escape hatch** - prefer bounded `spawn_blocking` or an owned thread with channel handoff; structurally blocked by the tokio-routing rules. *tier: warm | detector: enforced ast-grep `arch.no-raw-tokio-task` | already-enforced*
