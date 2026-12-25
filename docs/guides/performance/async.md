# Async and concurrency

*Tier legend and index: [performance.md](../performance.md).*

## Locks and futures

| Rule | Tier | Detector | Status |
| --- | --- | --- | --- |
| Clone data under a sync lock guard, drop the guard, then `.await`. | warm | clippy `await_holding_lock`, devtools `await_under_guard` | enforced |
| Drop lock guards before unrelated work. | warm | clippy `significant_drop_tightening` | preventive |
| Run independent futures with `try_join!` or `try_join_all` (HLS playlist and key loads). | warm | `idioms.join-of-join-alls`, manual | enforced |
| Take a read guard on `kithara_platform::sync::RwLock` when only reading. | warm | clippy `readonly_write_lock` | preventive |
| Use `AtomicBool` (`Release`/`Acquire`) for a lone flag instead of `Mutex<bool>`. | cold | `just lint audit-clippy` (`mutex_atomic`) | `crates/kithara-ffi/src/core/item.rs` |
| Use `kithara_platform::sync::Mutex` for plain data; use `tokio::sync::Mutex` only across `.await`. | warm | clippy `await_holding_lock`, devtools `await_under_guard` | enforced |

## Tokio workers and channels

| Rule | Tier | Detector | Status |
| --- | --- | --- | --- |
| Run decode and resample on an owned RT thread. Bound one-shot blocking work in `spawn_blocking`. | hot | `arch.no-raw-no-block`, `rtsan-async`, poll-budget census | enforced |
| Bound `try_recv` drains to control-plane volume and keep the loop body trivial. | warm | `no_block` poll-budget census, manual | `kithara-hls` peer eviction |
| Drop large locals before `.await`. Pass `Bytes`, move buffers into `spawn_blocking`, and `Box::pin` only at boundaries. | hot | `just lint audit-clippy` (`large_futures`) | preventive |
| Hoist stateful futures in `select!` with `interval` or `tokio::pin!`. Add `biased` when safe and keep arms cancel-safe. | warm | manual | `crates/kithara-hls/src/peer/live.rs` |
| Feed one long-lived worker from bounded `mpsc` with `recv_many` instead of spawning per tiny CPU item. One spawn per fetch is fine. | warm | `arch.no-raw-tokio-task` (routing only), manual | preventive |
| Size bounded `kithara_platform::tokio::sync::mpsc::channel` to the target. Use `watch` for latest state, `oneshot` for replies, and `broadcast` for fan-out. | warm | manual (backlog `unbounded_channel(` census) | `kithara-hls` `stream/hls.rs`, `kithara-download` `downloader.rs` |
| Comment any provably rate-limited `unbounded_channel`. Use a fixed-capacity SPSC ring at the RT edge. | warm | manual | present |
| Forward the callee future (`impl Future<Output = V> + '_` or `std::future::ready()`) instead of a single-await `async fn`. | cold | `rust.no-thin-async-wrapper` | enforced |
