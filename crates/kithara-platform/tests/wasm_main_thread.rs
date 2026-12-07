#![cfg(target_arch = "wasm32")]

wasm_bindgen_test::wasm_bindgen_test_configure!(run_in_browser);

use std::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};

use kithara_platform::{
    sync::{
        Arc, Notify, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
    tokio::{
        sync::{OnceCell, Semaphore, broadcast, mpsc, oneshot, watch},
        task::spawn as spawn_local,
    },
};
use kithara_test_utils::wait_until;
use wasm_bindgen_test::wasm_bindgen_test;

const HOT_ITERS: usize = 2_000;
const ONCE_CELLS: usize = 500;
const MPSC_ITEMS: usize = 16;

fn init_main_thread() {
    assert!(thread::is_main_thread(), "must run on browser main thread");
    thread::set_wasm_shim_name("wasm-bindgen-test");
}

async fn await_worker_start(ready: &AtomicBool, go: &AtomicBool) {
    wait_until(Duration::from_secs(5), "worker start", || {
        ready.load(Ordering::Acquire)
    })
    .await
    .expect("worker started");
    go.store(true, Ordering::Release);
}

fn await_go(ready: &AtomicBool, go: &AtomicBool) {
    ready.store(true, Ordering::Release);
    while !go.load(Ordering::Acquire) {
        std::hint::spin_loop();
    }
}

fn poll_once<F: Future + Unpin>(fut: &mut F) -> Poll<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    std::pin::Pin::new(fut).poll(&mut cx)
}

fn run_with_worker_progress(progress: &AtomicUsize, mut operation: impl FnMut()) {
    for _ in 0..HOT_ITERS {
        let before = progress.load(Ordering::Acquire);
        loop {
            operation();
            if progress.load(Ordering::Acquire) != before {
                break;
            }
        }
    }
    assert!(progress.load(Ordering::Acquire) >= HOT_ITERS);
}

#[wasm_bindgen_test]
fn regression_receiver_drop_closes_queued_replies_with_live_senders() {
    init_main_thread();
    let (tx, rx) = mpsc::channel(1);
    let (utx, urx) = mpsc::unbounded_channel();
    let (reply, response) = oneshot::channel::<()>();
    let (unbounded_reply, unbounded_response) = oneshot::channel::<()>();
    tx.try_send(reply).expect("queue bounded reply");
    utx.send(unbounded_reply).expect("queue unbounded reply");
    drop(rx);
    drop(urx);

    let mut response = pin!(response);
    let mut unbounded_response = pin!(unbounded_response);
    assert!(matches!(poll_once(&mut response), Poll::Ready(Err(_))));
    assert!(matches!(
        poll_once(&mut unbounded_response),
        Poll::Ready(Err(_))
    ));
    let (reply, _) = oneshot::channel();
    let (unbounded_reply, _) = oneshot::channel();
    assert!(matches!(
        tx.try_send(reply),
        Err(mpsc::TrySendError::Closed(_))
    ));
    assert!(utx.send(unbounded_reply).is_err());
}

#[wasm_bindgen_test]
fn regression_notify_broadcast_reaches_unpolled_futures_without_spending_permit() {
    init_main_thread();
    let notify = Notify::new();
    let mut waiting = pin!(notify.notified());
    let mut unpolled = pin!(notify.notified());
    assert_eq!(poll_once(&mut waiting), Poll::Pending);
    notify.notify_waiters();
    assert_eq!(poll_once(&mut waiting), Poll::Ready(()));
    assert_eq!(poll_once(&mut unpolled), Poll::Ready(()));
    let mut after_broadcast = pin!(notify.notified());
    assert_eq!(poll_once(&mut after_broadcast), Poll::Pending);

    let stored = Notify::new();
    stored.notify_one();
    let mut before_broadcast = pin!(stored.notified());
    stored.notify_waiters();
    assert_eq!(poll_once(&mut before_broadcast), Poll::Ready(()));
    let mut consumes_permit = pin!(stored.notified());
    assert_eq!(poll_once(&mut consumes_permit), Poll::Ready(()));
    let mut no_permit = pin!(stored.notified());
    assert_eq!(poll_once(&mut no_permit), Poll::Pending);
}

#[wasm_bindgen_test]
async fn broadcast_main_thread_send_contends_with_worker_receiver() {
    init_main_thread();
    let (tx, mut worker_rx) = broadcast::channel::<usize>(16);
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));

    let worker = thread::spawn({
        let tx = tx.clone();
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let progress = Arc::clone(&progress);
        move || {
            await_go(&ready, &go);
            while !stop.load(Ordering::Acquire) {
                let _ = worker_rx.try_recv();
                let mut sub = tx.subscribe();
                let _ = sub.try_recv();
                progress.fetch_add(1, Ordering::Release);
            }
        }
    });

    await_worker_start(&ready, &go).await;
    run_with_worker_progress(&progress, || {
        tx.send(1).expect("worker receiver alive");
    });
    stop.store(true, Ordering::Release);
    worker.join_async().await.expect("broadcast worker joined");

    let (tx2, mut rx2) = broadcast::channel::<usize>(2);
    for i in 0..5 {
        tx2.send(i).expect("live receiver");
    }
    assert_eq!(
        rx2.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(3))
    );
    assert_eq!(rx2.recv().await, Ok(3));
    assert_eq!(rx2.recv().await, Ok(4));
    drop(tx2);
    assert_eq!(rx2.recv().await, Err(broadcast::error::RecvError::Closed));
}

#[wasm_bindgen_test]
async fn notify_main_thread_notified_contends_with_worker_notify_one() {
    init_main_thread();
    let notify = Arc::new(Notify::new());
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));

    let worker = thread::spawn({
        let notify = Arc::clone(&notify);
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let progress = Arc::clone(&progress);
        move || {
            await_go(&ready, &go);
            while !stop.load(Ordering::Acquire) {
                notify.notify_one();
                progress.fetch_add(1, Ordering::Release);
            }
        }
    });

    await_worker_start(&ready, &go).await;
    run_with_worker_progress(&progress, || {
        let mut fut = pin!(notify.notified());
        let _ = poll_once(&mut fut);
    });
    stop.store(true, Ordering::Release);
    worker.join_async().await.expect("notify worker joined");

    let cancel_notify = Notify::new();
    {
        let mut first = pin!(cancel_notify.notified());
        assert_eq!(poll_once(&mut first), Poll::Pending);
        cancel_notify.notify_one();
    }

    let mut second = pin!(cancel_notify.notified());
    assert_eq!(poll_once(&mut second), Poll::Ready(()));
}

#[wasm_bindgen_test]
async fn watch_main_thread_borrows_and_awaits_while_worker_sends() {
    init_main_thread();
    let (tx, mut rx) = watch::channel(0usize);
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));

    let worker = thread::spawn({
        let tx = tx.clone();
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let progress = Arc::clone(&progress);
        move || {
            await_go(&ready, &go);
            let mut n = 1usize;
            while !stop.load(Ordering::Acquire) {
                let _ = tx.send(n);
                let _ = tx.send_replace(n + 1);
                n = n.wrapping_add(2);
                progress.fetch_add(1, Ordering::Release);
            }
        }
    });

    await_worker_start(&ready, &go).await;
    run_with_worker_progress(&progress, || {
        let a = rx.borrow();
        let b = rx.borrow();
        assert_eq!(*a, *b);
        drop((a, b));
        let _ = rx.borrow_and_update();
    });
    stop.store(true, Ordering::Release);
    worker.join_async().await.expect("watch worker joined");

    let next = *rx.borrow_and_update() + 1;
    tx.send(next).expect("receiver alive");
    rx.changed().await.expect("watch changed");
    assert_eq!(*rx.borrow(), next);
    let waited = rx.wait_for(|v| *v == next).await.expect("wait_for matched");
    assert_eq!(*waited, next);
}

#[wasm_bindgen_test]
async fn once_lock_main_thread_races_worker_initialization() {
    init_main_thread();
    let cells: Arc<Vec<OnceLock<usize>>> =
        Arc::new((0..ONCE_CELLS).map(|_| OnceLock::new()).collect());
    let entered = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicUsize::new(0));

    let worker = thread::spawn({
        let cells = Arc::clone(&cells);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        move || {
            for (idx, cell) in cells.iter().enumerate() {
                let value = cell.get_or_init(|| {
                    entered.store(idx + 1, Ordering::Release);
                    while release.load(Ordering::Acquire) != idx + 1 {
                        std::hint::spin_loop();
                    }
                    idx
                });
                assert_eq!(*value, idx);
            }
        }
    });

    for (idx, cell) in cells.iter().enumerate() {
        wait_until(Duration::from_secs(5), "worker owns initializer", || {
            entered.load(Ordering::Acquire) == idx + 1
        })
        .await
        .expect("worker entered initialization");
        assert!(cell.get().is_none(), "worker has not published the value");
        release.store(idx + 1, Ordering::Release);
        let value = cell.get_or_init(|| panic!("worker must own initialization"));
        assert_eq!(*value, idx);
    }
    worker.join_async().await.expect("once_lock worker joined");
}

#[wasm_bindgen_test]
async fn cancelled_mpsc_receives_preserve_the_next_value_and_drain_on_close() {
    init_main_thread();
    let (tx, mut rx): (mpsc::Sender<usize>, mpsc::Receiver<usize>) = mpsc::channel(1);
    let (utx, mut urx): (mpsc::UnboundedSender<usize>, mpsc::UnboundedReceiver<usize>) =
        mpsc::unbounded_channel();

    {
        let mut bounded = pin!(rx.recv());
        let mut unbounded = pin!(urx.recv());
        assert_eq!(poll_once(&mut bounded), Poll::Pending);
        assert_eq!(poll_once(&mut unbounded), Poll::Pending);
    }

    tx.try_send(41)
        .expect("bounded send after cancelled receive");
    utx.send(42)
        .expect("unbounded send after cancelled receive");
    drop(tx);
    drop(utx);

    assert_eq!(rx.try_recv(), Ok(41));
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(urx.poll_recv(&mut cx), Poll::Ready(Some(42)));
    assert_eq!(rx.recv().await, None);
    assert_eq!(urx.recv().await, None);
    assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert_eq!(urx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
}

#[wasm_bindgen_test]
async fn mpsc_semaphore_and_once_cell_contend_across_main_and_worker() {
    init_main_thread();
    let (tx, mut rx) = mpsc::channel::<usize>(4);
    let (utx, mut urx) = mpsc::unbounded_channel::<usize>();
    let sem = Arc::new(Semaphore::new(1));
    let held = Arc::clone(&sem)
        .acquire_owned()
        .await
        .expect("initial permit");
    let cell = Arc::new(OnceCell::<usize>::default());
    let cell_calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(AtomicUsize::new(0));

    let worker = thread::spawn({
        let sem = Arc::clone(&sem);
        let cell = Arc::clone(&cell);
        let cell_calls = Arc::clone(&cell_calls);
        let ready = Arc::clone(&ready);
        let go = Arc::clone(&go);
        let stop = Arc::clone(&stop);
        let progress = Arc::clone(&progress);
        move || {
            await_go(&ready, &go);
            let async_done = spawn_local({
                let sem = Arc::clone(&sem);
                let cell = Arc::clone(&cell);
                let cell_calls = Arc::clone(&cell_calls);
                async move {
                    let permit = sem.acquire_owned().await.expect("worker permit");
                    drop(permit);
                    for i in 0..MPSC_ITEMS {
                        tx.send(100 + i).await.expect("bounded send");
                    }
                    utx.send(201).expect("unbounded send");
                    let _ = cell
                        .get_or_try_init(|| async {
                            cell_calls.fetch_add(1, Ordering::AcqRel);
                            Ok::<_, ()>(42usize)
                        })
                        .await;
                }
            });
            while !stop.load(Ordering::Acquire) {
                let mut acquire = pin!(Arc::clone(&sem).acquire_owned());
                let _ = poll_once(&mut acquire);
                progress.fetch_add(1, Ordering::Release);
            }
            drop(async_done);
        }
    });

    await_worker_start(&ready, &go).await;
    run_with_worker_progress(&progress, || {
        let mut acquire = pin!(Arc::clone(&sem).acquire_owned());
        let _ = poll_once(&mut acquire);
    });
    stop.store(true, Ordering::Release);
    drop(held);

    for i in 0..MPSC_ITEMS {
        assert_eq!(rx.recv().await, Some(100 + i));
    }
    assert_eq!(urx.recv().await, Some(201));
    let _permit = Arc::clone(&sem).acquire_owned().await.expect("main permit");
    let value = cell
        .get_or_try_init(|| async {
            cell_calls.fetch_add(1, Ordering::AcqRel);
            Ok::<_, ()>(42usize)
        })
        .await;
    assert_eq!(value, Ok(&42));
    assert_eq!(cell_calls.load(Ordering::Acquire), 1);

    let retry_cell = OnceCell::<usize>::const_new();
    assert_eq!(
        retry_cell.get_or_try_init(|| async { Err("boom") }).await,
        Err("boom")
    );
    assert_eq!(
        retry_cell
            .get_or_try_init(|| async { Ok::<_, &str>(7) })
            .await,
        Ok(&7)
    );

    worker.join_async().await.expect("worker joined");
}
