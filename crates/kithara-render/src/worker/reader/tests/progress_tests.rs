use kithara_platform::time::{Duration, WallInstant};
use kithara_test_utils::kithara;
use kithara_worker::{
    DispatcherConfig, Event, Observer, Task, TaskConfig, TickResult, Wake, Worker, WorkerConfig,
};

use super::transport_tests::receive_notice;
use crate::{
    mock::pcm_fixture::{PcmFixture, chunk},
    worker::{
        PcmPacket,
        reader::{PcmProducer, PcmReceiver, mock},
        wait_for_packet,
    },
};

struct ProducerTask {
    producer: PcmProducer,
    started: bool,
    next: usize,
    produced: std::sync::mpsc::Sender<()>,
}

impl Task for ProducerTask {
    fn tick(&mut self) -> TickResult {
        if !std::mem::replace(&mut self.started, true) {
            return TickResult::Backpressured;
        }
        if let Some(packet) = self.producer.reclaim() {
            drop(packet);
        }
        if self.next == 32 {
            return TickResult::Backpressured;
        }
        let samples = vec![f32::from(u16::try_from(self.next).expect("packet index")); 480];
        if self
            .producer
            .push(PcmPacket::Chunk(Box::new(chunk(
                kithara_signal::SegmentId::FIRST,
                &samples,
            ))))
            .is_err()
        {
            return TickResult::Backpressured;
        }
        self.producer.signal();
        self.producer.flush();
        self.next += 1;
        self.produced.send(()).expect("output notice");
        TickResult::Progress
    }
}

struct DemandObserver {
    wake: std::sync::Arc<std::sync::OnceLock<Wake>>,
    parked: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<u64>)>,
}

impl DemandObserver {
    fn park_until_demand(&mut self) {
        if let Some((parked, baseline)) = self.parked.take() {
            let wake = self.wake.get().expect("dispatcher wake installed");
            parked.send(()).expect("producer is empty and parked");
            let baseline = receive_notice(&baseline);
            wait_for_demand(wake, baseline);
        }
    }
}

impl Observer for DemandObserver {
    fn on_event(&mut self, event: Event) {
        if matches!(event, Event::Backpressured(_)) {
            self.park_until_demand();
        }
    }
}

#[kithara::flash(io)]
#[kithara::hang_watchdog]
pub(super) fn wait_for_demand(wake: &Wake, baseline: u64) {
    loop {
        hang_tick!();
        let (signals, pending) = kithara_worker::mock::wake_state(wake);
        if signals > baseline || pending {
            hang_reset!();
            return;
        }
        hang_park!(|remaining: Duration| {
            std::thread::sleep(remaining.min(Duration::from_micros(100)));
        });
    }
}

#[kithara::test(native, tokio, timeout(Long))]
#[kithara::hang_watchdog]
#[case::blocking_offline(true)]
#[case::paced_nonblocking(false)]
async fn a_live_producer_serves_consumed_packets_without_underruns(#[case] blocking: bool) {
    const INITIAL_LEAD: usize = 4;

    let wake_slot = std::sync::Arc::new(std::sync::OnceLock::new());
    let (parked, empty) = std::sync::mpsc::channel();
    let (arm_demand, armed) = std::sync::mpsc::channel();
    let (produced, output) = std::sync::mpsc::channel();
    let worker = Worker::new(WorkerConfig::new());
    let dispatcher = worker.dispatcher(
        DispatcherConfig::builder()
            .name("consumer-progress")
            .observer(DemandObserver {
                wake: std::sync::Arc::clone(&wake_slot),
                parked: Some((parked, armed)),
            })
            .build(),
    );
    let wake = dispatcher.wake_handle();
    assert!(wake_slot.set(wake.clone()).is_ok());
    let mut fixture = PcmFixture::with_wake(INITIAL_LEAD, blocking, wake.clone()).await;
    let producer = fixture.producer.take().expect("producer owner");
    let _task = dispatcher
        .register(TaskConfig::new(), move |_| ProducerTask {
            producer,
            produced,
            started: false,
            next: 0,
        })
        .expect("register live producer");
    receive_notice(&empty);
    let baseline = kithara_worker::mock::wake_state(&wake).0;
    arm_demand
        .send(baseline)
        .expect("arm observer with post-registration wake baseline");
    let mut receiver = fixture.receiver.take().expect("receiver");
    if blocking {
        receiver = kithara_platform::tokio::task::spawn_sync(move || {
            wait_for_packet(&receiver);
            receiver
        })
        .await
        .expect("off-RT packet wait");
    } else {
        assert!(receiver.pop().is_none(), "the first poll states demand");
    }
    for _ in 0..INITIAL_LEAD {
        receive_notice(&output);
    }
    assert_eq!(
        kithara_worker::mock::wake_state(&wake).0,
        baseline + u64::from(blocking),
        "only the explicit off-RT wait signals the producer immediately"
    );
    let mut underruns = 0;
    let started = WallInstant::now();
    for expected in 0..32 {
        hang_tick!();
        if blocking {
            receiver = kithara_platform::tokio::task::spawn_sync(move || {
                wait_for_packet(&receiver);
                receiver
            })
            .await
            .expect("off-RT packet wait");
        }
        match receiver.pop() {
            Some(PcmPacket::Chunk(packet)) => {
                assert_eq!(packet.frames(), 480);
                assert!(packet.samples.iter().all(|sample| {
                    *sample == f32::from(u16::try_from(expected).expect("packet index"))
                }));
                receiver
                    .recycle(PcmPacket::Chunk(packet))
                    .expect("packet returns to producer");
                hang_reset!();
            }
            _ => underruns += 1,
        }
        let _real_io = kithara_platform::flash::real_io();
        kithara_platform::time::sleep(Duration::from_millis(10)).await;
        hang_tick!();
    }
    assert!(started.elapsed() >= Duration::from_millis(320));
    assert_eq!(underruns, 0, "paced callbacks never wait for PCM");
    fixture.receiver = Some(receiver);
    dispatcher.shutdown();
}

#[kithara::test(native, tokio)]
#[case::blocking_offline(true)]
#[case::paced_nonblocking(false)]
async fn a_delayed_registration_wake_does_not_release_the_parked_producer_without_demand(
    #[case] blocking: bool,
) {
    let wake = Wake::default();
    let wake_slot = std::sync::Arc::new(std::sync::OnceLock::new());
    assert!(wake_slot.set(wake.clone()).is_ok());
    let (parked, empty) = std::sync::mpsc::channel();
    let (arm_demand, armed) = std::sync::mpsc::channel();
    let (produced, output) = std::sync::mpsc::channel();
    let mut fixture = PcmFixture::with_wake(4, blocking, wake.clone()).await;
    let mut producer = fixture.producer.take().expect("producer owner");
    let mut observer = DemandObserver {
        wake: std::sync::Arc::clone(&wake_slot),
        parked: Some((parked, armed)),
    };
    let worker = kithara_platform::thread::spawn(move || {
        observer.park_until_demand();
        let samples = vec![0.0_f32; 480];
        producer
            .push(PcmPacket::Chunk(Box::new(chunk(
                kithara_signal::SegmentId::FIRST,
                &samples,
            ))))
            .expect("first packet fits");
        producer.signal();
        producer.flush();
        produced.send(()).expect("output notice");
        producer
    });

    receive_notice(&empty);
    wake.wake();
    let baseline = kithara_worker::mock::wake_state(&wake).0;
    arm_demand
        .send(baseline)
        .expect("arm observer with post-registration wake baseline");
    let (output, early) = kithara_platform::tokio::task::spawn_sync(move || {
        let early = output.recv_timeout(Duration::from_millis(2));
        (output, early)
    })
    .await
    .expect("pre-demand window completes");
    assert!(
        early.is_err(),
        "producer must stay parked until consumer demand"
    );

    let mut receiver = fixture.receiver.take().expect("receiver");
    if blocking {
        receiver = kithara_platform::tokio::task::spawn_sync(move || {
            wait_for_packet(&receiver);
            receiver
        })
        .await
        .expect("off-RT packet wait");
    } else {
        assert!(receiver.pop().is_none(), "the first poll states demand");
    }
    receive_notice(&output);
    assert_eq!(
        kithara_worker::mock::wake_state(&wake).0,
        baseline + u64::from(blocking),
        "a delayed registration wake must not satisfy consumer demand"
    );

    fixture.producer = Some(
        kithara_platform::tokio::task::spawn_sync(move || worker.join())
            .await
            .expect("off-RT producer join")
            .expect("producer thread joins"),
    );
    fixture.receiver = Some(receiver);
}

#[kithara::test(tokio, native, timeout(Long))]
#[case::offline(wait_for_packet)]
#[case::mock(mock::wait_for_packet)]
async fn wait_for_packet_rewakes_producer_when_first_wake_is_missed(
    #[case] wait_fn: fn(&PcmReceiver),
) {
    let wake = Wake::default();
    let mut fixture = PcmFixture::with_wake(4, true, wake.clone()).await;
    let mut producer = fixture.producer.take().expect("producer owner");
    let baseline = kithara_worker::mock::wake_state(&wake).0;
    let worker_wake = wake.clone();
    let worker = kithara_platform::thread::spawn(move || {
        let mut seen = baseline;
        let deadline = WallInstant::now() + Duration::from_secs(2);
        while seen < baseline + 2 && WallInstant::now() < deadline {
            let next = kithara_worker::mock::wake_state(&worker_wake).0;
            if next > seen {
                seen = next;
                continue;
            }
            kithara_platform::thread::sleep(Duration::from_millis(5));
        }
        if seen >= baseline + 2 {
            let samples = vec![0.0_f32; 480];
            producer
                .push(PcmPacket::Chunk(Box::new(chunk(
                    kithara_signal::SegmentId::FIRST,
                    &samples,
                ))))
                .expect("packet fits after retry wake");
            producer.signal();
            producer.flush();
        }
        producer
    });

    let receiver = fixture.receiver.take().expect("receiver");
    let receiver = kithara_platform::tokio::task::spawn_sync(move || {
        wait_fn(&receiver);
        receiver
    })
    .await
    .expect("wait_for_packet completes after retry wake");

    assert!(
        kithara_worker::mock::wake_state(&wake).0 >= baseline + 2,
        "wait_for_packet must re-wake the producer when the first wake is missed"
    );
    fixture.producer = Some(
        kithara_platform::tokio::task::spawn_sync(move || worker.join())
            .await
            .expect("producer thread joins")
            .expect("producer thread ok"),
    );
    fixture.receiver = Some(receiver);
}
