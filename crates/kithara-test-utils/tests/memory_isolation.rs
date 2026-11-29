#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::{
    hint::black_box,
    sync::{Arc, Barrier, mpsc},
    thread,
};

use kithara_test_utils::{
    kithara,
    kithara_platform::time::Duration,
    memory::{self, Counting},
};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Measurement {
    held: Vec<u8>,
    subsystem: Vec<u8>,
    heap: memory::Heap,
    live: usize,
}

fn measure_worker_allocations(harness_bytes: usize, subsystem_bytes: usize) -> Measurement {
    const HELD_BYTES: usize = 4096;

    let harness_sync = Barrier::new(2);

    let (before, held, subsystem, heap, during) = thread::scope(|scope| {
        let harness = scope.spawn(|| {
            let _exclusion = memory::exclude_current_thread();
            harness_sync.wait();
            harness_sync.wait();
            let foreign = black_box(vec![0_u8; harness_bytes]);
            harness_sync.wait();
            harness_sync.wait();
            drop(foreign);
        });

        harness_sync.wait();
        let before = memory::live_bytes();
        let ((held, subsystem), heap) = memory::measure(|| {
            let held = black_box(vec![0_u8; HELD_BYTES]);
            harness_sync.wait();
            harness_sync.wait();

            let (send, receive) = mpsc::channel();
            let subsystem_worker = scope.spawn(move || {
                let subsystem = black_box(vec![0_u8; subsystem_bytes]);
                send.send(subsystem)
                    .expect("the subsystem receiver is alive");
            });
            subsystem_worker
                .join()
                .expect("the subsystem worker must finish");
            let subsystem = receive
                .recv()
                .expect("the subsystem worker sent its allocation");
            (held, subsystem)
        });
        let during = memory::live_bytes();
        harness_sync.wait();
        harness.join().expect("the harness worker must finish");
        (before, held, subsystem, heap, during)
    });

    Measurement {
        held,
        subsystem,
        heap,
        live: during.saturating_sub(before),
    }
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn measure_excludes_harness_threads_and_counts_subsystem_threads() {
    const HELD_BYTES: usize = 4096;
    const HARNESS_BYTES: usize = 8192;
    const SUBSYSTEM_BYTES: usize = 2048;

    let _warmup = measure_worker_allocations(0, 0);
    let harnessed = measure_worker_allocations(HARNESS_BYTES, SUBSYSTEM_BYTES);
    let counted = measure_worker_allocations(0, SUBSYSTEM_BYTES);
    let control = measure_worker_allocations(0, 0);

    assert_eq!(harnessed.held.len(), HELD_BYTES);
    assert_eq!(harnessed.subsystem.len(), SUBSYSTEM_BYTES);
    assert_eq!(harnessed.heap.held, counted.heap.held);
    assert_eq!(harnessed.live, counted.live);
    assert_eq!(counted.heap.held, control.heap.held + SUBSYSTEM_BYTES);
    assert_eq!(counted.live, control.live + SUBSYSTEM_BYTES);
    assert!(harnessed.heap.peak >= harnessed.heap.held);
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn worker_allocations_remain_visible_after_the_shared_owner_drops() {
    const LEAK_BYTES: usize = 8192;

    let sync = Barrier::new(2);
    let (send, receive) = mpsc::sync_channel(1);

    let (before, with_owner, after_drop, after_release) = thread::scope(|scope| {
        let worker = scope.spawn(|| {
            sync.wait();
            sync.wait();
            let retained = Arc::new(black_box(vec![0_u8; LEAK_BYTES]));
            send.send(Arc::clone(&retained))
                .expect("the shared-owner receiver is alive");
            sync.wait();
            sync.wait();
            drop(retained);
            sync.wait();
            sync.wait();
        });

        sync.wait();
        let before = memory::live_bytes();
        sync.wait();
        sync.wait();
        let owner = receive.recv().expect("the worker sent its shared owner");
        let with_owner = memory::live_bytes();
        drop(owner);
        let after_drop = memory::live_bytes();
        sync.wait();
        sync.wait();
        let after_release = memory::live_bytes();
        sync.wait();
        worker.join().expect("the retaining worker must finish");
        (before, with_owner, after_drop, after_release)
    });

    assert!(with_owner >= before + LEAK_BYTES);
    assert_eq!(after_drop, with_owner);
    assert!(after_release + LEAK_BYTES <= after_drop);
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn excluded_allocation_freed_and_reallocated_on_counted_thread_keeps_balance() {
    const ANCHOR_BYTES: usize = 32_768;
    const EXCLUDED_BYTES: usize = 8192;
    const GROWN_BYTES: usize = 16_384;
    const SHRUNK_BYTES: usize = 4096;
    const PROBE_BYTES: usize = 4096;

    let anchor = black_box(vec![0_u8; ANCHOR_BYTES]);
    let sync = Barrier::new(2);
    let (send, receive) = mpsc::sync_channel::<Vec<u8>>(1);

    let (before, after_recv, after_grow, after_shrink, after_drop, during_probe, after_probe) =
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let _exclusion = memory::exclude_current_thread();
                sync.wait();
                let buf = black_box(vec![0_u8; EXCLUDED_BYTES]);
                send.send(buf).expect("the counted receiver is alive");
                sync.wait();
                sync.wait();
            });

            sync.wait();
            let before = memory::live_bytes();
            sync.wait();
            let mut buf = receive
                .recv()
                .expect("the excluded worker sent its allocation");
            let after_recv = memory::live_bytes();
            buf.reserve_exact(GROWN_BYTES);
            let after_grow = memory::live_bytes();
            buf.truncate(SHRUNK_BYTES);
            buf.shrink_to_fit();
            let after_shrink = memory::live_bytes();
            drop(buf);
            let after_drop = memory::live_bytes();
            let probe = black_box(vec![0_u8; PROBE_BYTES]);
            let during_probe = memory::live_bytes();
            drop(probe);
            let after_probe = memory::live_bytes();
            sync.wait();
            worker.join().expect("the excluded worker must finish");
            (
                before,
                after_recv,
                after_grow,
                after_shrink,
                after_drop,
                during_probe,
                after_probe,
            )
        });

    assert_eq!(after_recv, before);
    assert_eq!(after_grow, before);
    assert_eq!(after_shrink, before);
    assert_eq!(after_drop, before);
    assert_eq!(during_probe, before + PROBE_BYTES);
    assert_eq!(after_probe, before);
    drop(anchor);
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn counted_allocation_freed_on_excluded_thread_releases_balance() {
    const ANCHOR_BYTES: usize = 32_768;
    const COUNTED_BYTES: usize = 8192;

    let anchor = black_box(vec![0_u8; ANCHOR_BYTES]);
    let sync = Barrier::new(2);
    let (send, receive) = mpsc::sync_channel::<Vec<u8>>(1);

    let (before, while_held, after_excluded_drop) = thread::scope(|scope| {
        let worker = {
            let sync = &sync;
            scope.spawn(move || {
                let _exclusion = memory::exclude_current_thread();
                sync.wait();
                sync.wait();
                let buf = receive
                    .recv()
                    .expect("the counted sender sent its allocation");
                drop(buf);
                sync.wait();
                sync.wait();
            })
        };

        sync.wait();
        let before = memory::live_bytes();
        let buf = black_box(vec![0_u8; COUNTED_BYTES]);
        let while_held = memory::live_bytes();
        send.send(buf).expect("the excluded receiver is alive");
        sync.wait();
        sync.wait();
        let after_excluded_drop = memory::live_bytes();
        sync.wait();
        worker.join().expect("the excluded consumer must finish");
        (before, while_held, after_excluded_drop)
    });

    assert_eq!(while_held, before + COUNTED_BYTES);
    assert_eq!(after_excluded_drop, before);
    drop(anchor);
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn exclusion_guard_restores_previous_state_and_scales_past_inline_table() {
    const ANCHOR_BYTES: usize = 32_768;
    const BULK_ALLOCATIONS: usize = 512;
    const ALLOC_BYTES: usize = 256;
    const PROBE_BYTES: usize = 4096;

    let anchor = black_box(vec![0_u8; ANCHOR_BYTES]);
    let before = memory::live_bytes();

    let outer = memory::exclude_current_thread();
    let inner = memory::exclude_current_thread();
    let while_nested = black_box(vec![0_u8; PROBE_BYTES]);
    assert_eq!(memory::live_bytes(), before);

    drop(inner);
    let while_outer = black_box(vec![0_u8; PROBE_BYTES]);
    assert_eq!(memory::live_bytes(), before);

    let bulk: Vec<Vec<u8>> = (0..BULK_ALLOCATIONS)
        .map(|_| black_box(vec![0_u8; ALLOC_BYTES]))
        .collect();
    assert_eq!(memory::live_bytes(), before);

    drop(outer);
    drop((while_nested, while_outer, bulk));
    assert_eq!(memory::live_bytes(), before);

    let counted = black_box(vec![0_u8; PROBE_BYTES]);
    assert_eq!(memory::live_bytes(), before + PROBE_BYTES);
    drop(counted);
    assert_eq!(memory::live_bytes(), before);
    drop(anchor);
}

#[kithara::test(native, serial, flash(false), timeout(Duration::from_secs(10)))]
fn spawn_excluded_hides_thread_startup_and_teardown_from_measurement() {
    const ANCHOR_BYTES: usize = 32_768;
    const WORKERS: usize = 8;
    const PROBE_BYTES: usize = 4096;

    let anchor = black_box(vec![0_u8; ANCHOR_BYTES]);
    let mut stops = Vec::with_capacity(WORKERS);
    let mut workers = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let (stop, stopped) = mpsc::sync_channel::<()>(1);
        let worker = memory::spawn_excluded("excluded-worker", move || {
            let _ = stopped.recv();
        })
        .expect("spawn excluded worker");
        stops.push(stop);
        workers.push(worker);
    }

    let before = memory::live_bytes();
    let (held, heap) = memory::measure(|| black_box(vec![0_u8; PROBE_BYTES]));
    assert_eq!(heap.held, PROBE_BYTES);
    assert_eq!(memory::live_bytes(), before + PROBE_BYTES);

    drop(held);
    assert_eq!(memory::live_bytes(), before);

    drop(stops);
    for worker in workers {
        worker.join().expect("excluded worker must finish");
    }
    drop(anchor);
}
