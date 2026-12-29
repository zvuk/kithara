/// The tested API and shared driver must use the same Flash engine instance.
use kithara_platform as platform;
use kithara_test_utils::kithara;
use platform::{
    SerialLane,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
    tokio::sync::oneshot,
};

/// A job parked until the test opens it, so later jobs queue behind it.
struct Hold {
    cv: Condvar,
    open: Mutex<bool>,
}

impl Hold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cv: Condvar::default(),
            open: Mutex::new(false),
        })
    }

    fn release(&self) {
        *self.open.lock() = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let deadline = self.cv.instant() + Duration::from_secs(5);
        let mut open = self.open.lock();
        while !*open && self.cv.instant() < deadline {
            open = self.cv.wait_timeout(open, deadline);
        }
        assert!(*open, "test gate must be released before its deadline");
        drop(open);
    }
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn queued_jobs_run_after_the_last_handle_and_task_are_dropped() {
    let lane = SerialLane::default();
    let hold = Hold::new();
    let order = Arc::new(Mutex::new(Vec::new()));
    let (done, finished) = oneshot::channel();
    drop(lane.spawn({
        let hold = Arc::clone(&hold);
        let order = Arc::clone(&order);
        move || {
            hold.wait();
            order.lock().push(1);
        }
    }));
    drop(lane.spawn({
        let order = Arc::clone(&order);
        move || {
            order.lock().push(2);
            done.send(()).expect("queued job completed");
        }
    }));
    drop(lane);
    hold.release();

    finished.await.expect("queued job ran");
    assert_eq!(*order.lock(), [1, 2]);
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::panic::resume_unwind;

    use kithara_platform::{LaneError, thread, tokio::runtime::Builder};
    use kithara_test_utils::test::usdt;

    use super::*;

    /// Injects disposal unwinding without running unexpected-panic diagnostics.
    struct PanickingDrop(Arc<Mutex<usize>>);

    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            *self.0.lock() += 1;
            resume_unwind(Box::new("discarded lane result under test"));
        }
    }

    #[kithara::test(native, tokio, multi_thread, timeout(Long))]
    async fn jobs_queued_behind_a_running_job_share_its_thread_in_order() {
        let lane = SerialLane::default();
        let hold = Hold::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let record = |name: &'static str| {
            let order = Arc::clone(&order);
            move || {
                order.lock().push(name);
                thread::current().id()
            }
        };
        let (started, running) = oneshot::channel();
        let first = lane.spawn({
            let record = record("first");
            let hold = Arc::clone(&hold);
            move || {
                started.send(()).expect("first job started");
                hold.wait();
                record()
            }
        });
        running.await.expect("first job is running");
        let second = lane.spawn(record("second"));
        let third = lane.spawn(record("third"));
        hold.release();

        let threads = [
            first.await.expect("first job"),
            second.await.expect("second job"),
            third.await.expect("third job"),
        ];

        assert!(threads.iter().all(|id| *id == threads[0]));
        assert_eq!(*order.lock(), ["first", "second", "third"]);
    }

    #[kithara::test(native, tokio, multi_thread, timeout(Long))]
    async fn queued_jobs_on_one_lane_yield_between_turns_to_a_sibling_lane() {
        let sibling_runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("sibling runtime");
        let sibling_thread = platform::tokio::task::spawn_on(sibling_runtime.handle(), async {
            std::thread::current().id()
        })
        .await
        .expect("sibling runtime thread");
        let first = SerialLane::default();
        let second = SerialLane::new(sibling_runtime.handle().clone());
        let hold_first = Hold::new();
        let hold_second = Hold::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let trace = usdt::scope();
        let (started, running) = oneshot::channel();
        let a1_task = first.spawn({
            let hold_first = Arc::clone(&hold_first);
            let order = Arc::clone(&order);
            move || {
                started.send(()).expect("a1 started");
                hold_first.wait();
                order.lock().push("a1");
            }
        });
        let a2_task = first.spawn({
            let hold_second = Arc::clone(&hold_second);
            let order = Arc::clone(&order);
            move || {
                hold_second.wait();
                order.lock().push("a2");
            }
        });
        running.await.expect("a1 is running");
        let b1_task = second.spawn({
            let order = Arc::clone(&order);
            move || {
                order.lock().push("b1");
            }
        });
        trace
            .wait_for(|events| {
                events.iter().any(|event| {
                    event.probe == "serial_lane_submitted" && event.thread == sibling_thread
                })
            })
            .await;
        drop(trace);
        hold_first.release();

        platform::time::timeout(Duration::from_secs(2), b1_task)
            .await
            .expect("sibling lane runs before second queued job")
            .expect("b1");
        a1_task.await.expect("a1 completed");
        assert_eq!(*order.lock(), ["a1", "b1"]);
        hold_second.release();
        a2_task.await.expect("a2");
        assert_eq!(*order.lock(), ["a1", "b1", "a2"]);
        sibling_runtime.shutdown_background();
    }

    #[kithara::test(native, tokio, multi_thread, timeout(Long))]
    async fn a_panicking_job_reports_and_the_lane_keeps_serving() {
        let lane = SerialLane::default();
        let hold = Hold::new();
        let panicking = lane.spawn({
            let hold = Arc::clone(&hold);
            move || {
                hold.wait();
                resume_unwind(Box::new("lane job under test"));
            }
        });
        let after = lane.spawn(|| 7);
        hold.release();

        assert_eq!(panicking.await, Err(LaneError::Panicked));
        assert_eq!(after.await, Ok(7));
    }

    #[kithara::test(native, tokio, multi_thread, timeout(Long))]
    async fn a_discarded_result_panic_does_not_stop_queued_or_subsequent_jobs() {
        let lane = SerialLane::default();
        let hold = Hold::new();
        let drops = Arc::new(Mutex::new(0));
        let (started, running) = oneshot::channel();
        let discarded = lane.spawn({
            let hold = Arc::clone(&hold);
            let drops = Arc::clone(&drops);
            move || {
                started.send(()).expect("first job started");
                hold.wait();
                PanickingDrop(drops)
            }
        });
        running.await.expect("first job is running");
        drop(discarded);
        let queued = lane.spawn(|| 7);
        hold.release();

        let result = platform::time::timeout(Duration::from_secs(5), queued)
            .await
            .expect("queued job must survive result disposal panic");
        assert_eq!(result, Ok(7));
        assert_eq!(*drops.lock(), 1);
        assert_eq!(lane.spawn(|| 9).await, Ok(9));
    }

    #[kithara::test(native, tokio, timeout(Long))]
    async fn an_idle_lane_accepts_jobs_from_a_non_runtime_thread() {
        let lane = SerialLane::default();
        let trace = usdt::scope();
        #[cfg(feature = "flash")]
        assert!(kithara_test_utils::kithara_platform::flash::ambient_snapshot());
        assert_eq!(
            lane.spawn(|| {
                #[cfg(feature = "flash")]
                assert!(
                    kithara_test_utils::kithara_platform::flash::ambient_snapshot(),
                    "native lane work must inherit its test driver's Flash gate"
                );
                3
            })
            .await,
            Ok(3)
        );
        trace
            .wait_for(|events| events.iter().any(|event| event.probe == "serial_lane_idle"))
            .await;
        drop(trace);

        let submitter = std::thread::spawn(move || {
            assert!(platform::tokio::runtime::Handle::try_current().is_err());
            lane.spawn(|| 7)
        });
        let task = platform::tokio::task::spawn_sync(move || submitter.join())
            .await
            .expect("submitter joined")
            .expect("submission outside the runtime must succeed");
        assert_eq!(task.await, Ok(7));
    }

    #[kithara::test(native, tokio, timeout(Long))]
    async fn a_bound_lane_accepts_its_first_job_outside_tokio() {
        let lane = SerialLane::new(platform::tokio::runtime::Handle::current());
        let submitter = std::thread::spawn(move || {
            assert!(platform::tokio::runtime::Handle::try_current().is_err());
            lane.spawn(|| 7)
        });
        let task = platform::tokio::task::spawn_sync(move || submitter.join())
            .await
            .expect("submitter joined")
            .expect("bound submission needs no current runtime");
        assert_eq!(task.await, Ok(7));
    }

    #[kithara::test(native, tokio, timeout(Long))]
    async fn io_jobs_progress_while_the_runtime_blocking_worker_is_occupied() {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .expect("one blocking worker");
        let result = platform::tokio::task::spawn_on(runtime.handle(), async {
            let hold = Hold::new();
            let (entered, running) = oneshot::channel();
            let occupied = platform::tokio::task::spawn_sync({
                let hold = Arc::clone(&hold);
                move || {
                    entered.send(()).expect("blocking worker entered");
                    hold.wait();
                }
            });
            running.await.expect("blocking worker is occupied");
            let result = platform::time::timeout(
                Duration::from_secs(2),
                SerialLane::default().spawn(|| {
                    assert!(platform::tokio::runtime::Handle::try_current().is_ok());
                    7
                }),
            )
            .await;
            hold.release();
            occupied.await.expect("blocking worker released");
            assert_eq!(result.expect("I/O has independent capacity"), Ok(7));
        })
        .await;
        runtime.shutdown_background();
        result.expect("dedicated runtime task");
    }

    #[kithara::test(native, tokio, timeout(Long))]
    async fn a_stopped_owner_runtime_abandons_current_and_subsequent_jobs() {
        let runtime = Builder::new_current_thread().build().expect("runtime");
        let handle = runtime.handle().clone();
        runtime.shutdown_background();

        let lane = SerialLane::default();
        let task = {
            let _entered = handle.enter();
            lane.spawn(|| 7)
        };
        let result = platform::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("abandoned job must resolve");
        assert_eq!(result, Err(LaneError::Abandoned));
        let later = platform::time::timeout(Duration::from_secs(5), lane.spawn(|| 9))
            .await
            .expect("subsequent abandoned job must resolve");
        assert_eq!(later, Err(LaneError::Abandoned));
    }

    #[kithara::test(native, tokio, multi_thread, timeout(Long))]
    async fn a_started_drain_finishes_queued_cleanup_when_its_owner_runtime_stops() {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .expect("owner runtime");
        let lane = SerialLane::new(runtime.handle().clone());
        let hold = Hold::new();
        let cleaned = Arc::new(Mutex::new(false));
        let (started, running) = oneshot::channel();
        let first = lane.spawn({
            let hold = Arc::clone(&hold);
            move || {
                started.send(()).expect("first job started");
                hold.wait();
                11
            }
        });
        let cleanup = lane.spawn({
            let cleaned = Arc::clone(&cleaned);
            move || {
                assert!(platform::tokio::runtime::Handle::try_current().is_ok());
                *cleaned.lock() = true;
                22
            }
        });
        running.await.expect("first job is running");
        // Join the owner workers while the independent lane drain is still held.
        platform::tokio::task::spawn_sync(move || drop(runtime))
            .await
            .expect("owner runtime stopped");
        assert!(!*cleaned.lock());
        hold.release();

        let first_res = platform::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("running job finishes");
        let cleanup_res = platform::time::timeout(Duration::from_secs(5), cleanup)
            .await
            .expect("queued cleanup finishes");
        assert_eq!(first_res, Ok(11));
        assert_eq!(cleanup_res, Ok(22));
        assert!(*cleaned.lock());

        let retired =
            platform::time::timeout(Duration::from_secs(5), SerialLane::default().spawn(|| ()))
                .await
                .expect("worker turn retires");
        assert_eq!(retired, Ok(()));

        let post_shutdown = platform::time::timeout(Duration::from_secs(5), lane.spawn(|| 33))
            .await
            .expect("new drain after shutdown abandons");
        assert_eq!(post_shutdown, Err(LaneError::Abandoned));
    }
}
