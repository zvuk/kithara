use std::{net::SocketAddr, num::NonZeroU32};

use kithara_bufpool::{HasPool, RingProd, SampleBuffer};
use kithara_output::{LiveProducer, LiveSender};
use kithara_pcm_intake::{
    LiveIntakeControl, ReconfigurePolicy, STEREO_CHANNELS, push_stereo_interleaved,
    stereo_sample_capacities,
};
use kithara_platform::{
    CancelGroup, CancelScope, CancelToken,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_worker::{Dispatcher, DispatcherConfig, TaskConfig, TaskHandle, Wake};
use ringbuf::{HeapProd, HeapRb, traits::Split};

use super::task::BroadcastTask;
use crate::{
    BroadcastError, BroadcastResult,
    config::BroadcastConfig,
    server::{self, Origin},
    window::PlaylistSnapshot,
};

mod consts {
    pub(super) const CHANNELS: u16 = 2;
}

pub(crate) use kithara_pcm_intake::FormatChange;

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BroadcastStatus {
    pub url: Arc<str>,
    /// The stream is still taking audio; `false` once the tail is a VOD
    /// playlist.
    pub is_live: bool,
    pub dropped_samples: u64,
    pub segments: u64,
    /// Leading decoded PCM frames before this encoder's first input frame.
    /// The value comes from the native encoder and is refreshed on reconfigure.
    pub encoder_delay_frames: Option<u32>,
    pub bind_addr: SocketAddr,
    pub active_listeners: u32,
    pub served_requests: u64,
    pub last_error: Option<Arc<str>>,
}

#[derive(Default)]
pub(crate) struct Control {
    pub(crate) intake: LiveIntakeControl,
    dropped: AtomicU64,
}

impl Control {
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Acquire)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) dropped: AtomicU64,
    pub(crate) segments: AtomicU64,
}

/// Real-time broadcast endpoint. Pressure drops the unwritten stereo tail.
pub type BroadcastOutput = LiveSender<BroadcastFeed>;

/// Count missing samples without stopping the broadcast.
#[non_exhaustive]
pub struct BroadcastFeed {
    control: Arc<Control>,
    wake: Wake,
}

impl LiveProducer for BroadcastFeed {
    type Formats = HeapProd<FormatChange>;
    type Pcm = RingProd<SampleBuffer>;

    fn try_enter(&self) -> Option<impl Drop + '_> {
        self.control.intake.try_enter_write()
    }

    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool {
        self.control.intake.reconfigure(
            formats,
            FormatChange { spec, frame },
            ReconfigurePolicy::Finish,
        )
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        _frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        let (pushed, dropped) = push_stereo_interleaved(pcm, frames, left, right);
        if dropped > 0 {
            let count = u64::try_from(dropped).unwrap_or(u64::MAX);
            let total = self.control.dropped.load(Ordering::Relaxed);
            self.control
                .dropped
                .store(total.saturating_add(count), Ordering::Release);
        }
        pushed / STEREO_CHANNELS
    }

    fn finish(&self) {
        self.control.intake.finish();
    }

    fn defer(&self) {
        self.wake.defer();
    }
}

pub struct Broadcast;

impl Broadcast {
    /// # Errors
    ///
    /// Returns an error when configuration, encoding, binding, or worker
    /// admission fails.
    pub fn start<S>(
        config: BroadcastConfig<S>,
    ) -> BroadcastResult<(BroadcastOutput, BroadcastHandle)>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        config.validate()?;
        if config.channels != consts::CHANNELS {
            return Err(BroadcastError::LiveChannelCount {
                channels: config.channels,
            });
        }
        let (buffer_samples, tick_samples) =
            stereo_sample_capacities(config.buffer_frames.get(), config.tick_frames.get())
                .ok_or(BroadcastError::CapacityOverflow)?;
        let scratch = config.pools.get_with_len::<f32>(tick_samples)?;
        let (pcm_tx, pcm_rx) = config.pools.ring::<f32>(buffer_samples)?;
        let (format_tx, format_rx) = HeapRb::new(config.generation_capacity.get()).split();
        let control = Arc::new(Control::default());
        let (completed_tx, completed_rx) = mpsc::channel();
        let scope = CancelScope::new(config.cancel.clone());
        let bind = config.bind;
        let origin = Arc::new(Origin::new(
            Arc::from(server::master_playlist(config.bit_rate)),
            PlaylistSnapshot::empty(),
        ));
        let channels = config.channels;
        let sample_rate = config.sample_rate;
        let stop_timeout = config.stop_timeout;
        let dispatcher = config.worker.dispatcher(
            DispatcherConfig::builder()
                .name("kithara-broadcast")
                .cancel(CancelGroup::from(scope.token()))
                .capacity(config.dispatcher_capacity)
                .fairness_yield_interval(config.fairness_yield_interval)
                .idle_timeout(config.idle_timeout)
                .slow_tick_threshold(config.slow_tick_threshold)
                .task_burst(config.task_burst)
                .wait_timeout(config.wait_timeout)
                .build(),
        );
        let wake = dispatcher.wake_handle();
        let task_config = TaskConfig::new()
            .with_max_compute_tasks(config.max_compute_tasks)
            .with_priority(config.priority);
        let task = BroadcastTask::new(
            config,
            pcm_rx,
            format_rx,
            Arc::clone(&control),
            scratch,
            completed_tx,
            Arc::clone(&origin),
        )?;
        let counters = task.counters();
        let (bind_addr, server_thread) =
            match server::start(bind, Arc::clone(&origin), scope.token()) {
                Ok(started) => started,
                Err(error) => {
                    scope.cancel();
                    return Err(error);
                }
            };
        let Some(url_addr) = server::reachable_url_addr(bind_addr, server::resolve_lan_ip()) else {
            scope.cancel();
            let _ = server_thread.join();
            return Err(BroadcastError::Bind {
                addr: bind_addr,
                source: std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "no reachable LAN interface found",
                ),
            });
        };
        let url: Arc<str> = Arc::from(format!("http://{url_addr}/master.m3u8"));
        let task = match dispatcher.register(task_config, move |_| task) {
            Ok(task) => task,
            Err(error) => {
                scope.cancel();
                let _ = server_thread.join();
                return Err(error.into());
            }
        };
        let output = BroadcastOutput::new(
            BroadcastFeed {
                control: Arc::clone(&control),
                wake: wake.clone(),
            },
            AudioSpec::new(
                ChannelLayout::unspecified(channels),
                NonZeroU32::new(sample_rate).ok_or(BroadcastError::InvalidConfig {
                    field: "sample_rate",
                })?,
            ),
            pcm_tx,
            format_tx,
        );
        let handle = BroadcastHandle {
            control,
            counters,
            dispatcher,
            origin,
            scope,
            stop_timeout,
            task,
            wake,
            completed: Mutex::new(Some(completed_rx)),
            server_thread: Mutex::new(Some(server_thread)),
            url,
            bind_addr,
        };
        Ok((output, handle))
    }
}

pub struct BroadcastHandle {
    control: Arc<Control>,
    counters: Arc<Counters>,
    origin: Arc<Origin>,
    url: Arc<str>,
    bind_addr: SocketAddr,
    scope: CancelScope,
    dispatcher: Dispatcher,
    stop_timeout: Duration,
    completed: Mutex<Option<mpsc::Receiver<()>>>,
    server_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    task: TaskHandle,
    wake: Wake,
}

impl BroadcastHandle {
    #[must_use]
    pub fn status(&self) -> BroadcastStatus {
        let snapshot = self.origin.snapshot.load();
        BroadcastStatus {
            url: Arc::clone(&self.url),
            is_live: !snapshot.is_finished,
            dropped_samples: self.counters.dropped.load(Ordering::Relaxed),
            segments: self.counters.segments.load(Ordering::Relaxed),
            encoder_delay_frames: snapshot.encoder_delay_frames,
            bind_addr: self.bind_addr,
            active_listeners: self.origin.active_listeners(),
            served_requests: self.origin.served_requests(),
            last_error: self.origin.last_error(),
        }
    }

    /// Finish handed-over audio and keep serving the resulting VOD tail.
    /// Repeated calls have no effect.
    /// This waits for the encoder to drain; call it from a blocking task,
    /// never from an audio callback or an async runtime worker.
    pub fn stop(&self) {
        self.control.intake.finish();
        self.wake.wake();
        let completed = self.completed.lock().take();
        let Some(completed) = completed else {
            return;
        };
        let deadline = Instant::now() + self.stop_timeout;
        match completed.recv_timeout(deadline) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => {
                tracing::error!(timeout = ?self.stop_timeout, "the broadcast tail did not drain");
                self.task.cancel();
                self.scope.cancel();
                self.join_server();
            }
            Err(RecvTimeoutError::Disconnected) => {
                tracing::error!("the broadcast worker stopped without a completion report");
                self.scope.cancel();
                self.join_server();
            }
        }
    }

    #[must_use]
    pub fn token(&self) -> CancelToken {
        self.scope.token()
    }

    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub fn bind_addr(&self) -> SocketAddr {
        self.bind_addr
    }

    fn join_server(&self) {
        if let Some(thread) = self.server_thread.lock().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for BroadcastHandle {
    fn drop(&mut self) {
        self.control.intake.finish();
        self.scope.cancel();
        self.task.cancel();
        self.dispatcher.shutdown();
        self.join_server();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, SocketAddr, TcpStream},
    };

    use kithara_output::LiveOutput;
    use kithara_pcm_intake::{FormatQueue, pop_stereo_scratch};
    use kithara_stream::{AudioCodec, ContainerFormat};
    use kithara_test_utils::{
        TestBudget,
        bufpool::{TestPools, pools},
        kithara,
    };
    use kithara_worker::{Worker, WorkerConfig};

    use super::*;
    use crate::consts;

    fn config() -> BroadcastConfig<TestPools> {
        BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
            .segment_target(consts::TARGET)
            .build()
    }

    fn playlist(handle: &BroadcastHandle) -> Arc<str> {
        Arc::clone(&handle.origin.snapshot.load().playlist)
    }

    fn start() -> (BroadcastOutput, BroadcastHandle) {
        Broadcast::start(config()).expect("on air")
    }

    #[kithara::test(native)]
    fn native_encoder_delay_is_available_before_publication_and_after_finish() {
        let encoder = kithara_encode::StreamEncoder::builder()
            .backend(kithara_encode::StreamBackend::Fdk)
            .sample_rate(config().sample_rate)
            .channels(config().channels)
            .bit_rate(config().bit_rate)
            .timescale(config().sample_rate)
            .build()
            .expect("same native encoder");
        let native_delay = encoder.encoder_delay_frames();
        assert!(native_delay.is_some());
        let (_output, handle) = start();
        assert_eq!(handle.status().encoder_delay_frames, native_delay);
        handle.stop();
        assert_eq!(handle.status().encoder_delay_frames, native_delay);
    }

    #[kithara::test(native)]
    fn an_unsupported_profile_fails_without_fallback() {
        let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
            .codec(AudioCodec::Pcm)
            .container(ContainerFormat::Wav)
            .build();

        assert!(matches!(
            Broadcast::start(config),
            Err(BroadcastError::UnsupportedProfile {
                codec: AudioCodec::Pcm,
                container: ContainerFormat::Wav,
            })
        ));
    }

    fn write_second(output: &mut impl LiveOutput) {
        static LEFT: [f32; consts::BROADCAST_SAMPLE_RATE] =
            [consts::AMPLITUDE; consts::BROADCAST_SAMPLE_RATE];
        static RIGHT: [f32; consts::BROADCAST_SAMPLE_RATE] =
            [-consts::AMPLITUDE; consts::BROADCAST_SAMPLE_RATE];
        output.write_stereo(LEFT.len(), &LEFT, &RIGHT);
    }

    #[kithara::test(native)]
    fn full_ring_counts_missing_samples_and_places_formats_after_accepted_frames() {
        let control = Arc::new(Control::default());
        let (pcm, mut samples) = pools().ring::<f32>(4).expect("PCM ring");
        let (formats, changes) = HeapRb::new(1).split();
        let first = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
        let second = AudioSpec::stereo(NonZeroU32::new(44_100).expect("rate"));
        let mut output = BroadcastOutput::new(
            BroadcastFeed {
                control: Arc::clone(&control),
                wake: Wake::default(),
            },
            first,
            pcm,
            formats,
        );
        output.write_stereo(3, &[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        output.write_stereo(1, &[4.0], &[-4.0]);
        output.reconfigure(second);
        output.reconfigure(second);
        assert_eq!(control.dropped(), 4);
        assert!(!control.intake.is_generation_overflowed());
        output.reconfigure(first);
        assert!(control.intake.is_generation_overflowed());
        assert!(!control.intake.is_accepting());

        let mut scratch = [0.0; 4];
        assert_eq!(pop_stereo_scratch(&mut samples, &mut scratch), 4);
        assert_eq!(scratch, [1.0, -1.0, 2.0, -2.0]);
        let mut queue = FormatQueue::new(changes);
        assert_eq!(queue.due_format(1), None);
        let change = FormatChange {
            spec: second,
            frame: 2,
        };
        assert_eq!(queue.due_format(2), Some(change));
        output.write_stereo(1, &[5.0], &[-5.0]);
        assert_eq!(pop_stereo_scratch(&mut samples, &mut scratch), 0);
    }

    #[kithara::test(native)]
    fn a_final_gap_is_counted_before_the_tail_finishes() {
        let (mut output, handle) = start();
        write_second(&mut output);
        output.write_stereo(3, &[], &[]);
        handle.stop();

        let status = handle.status();
        assert_eq!(status.dropped_samples, 6);
        assert!(!status.is_live);
        assert!(status.last_error.is_none());
        assert!(playlist(&handle).contains("#EXT-X-ENDLIST\n"));
    }

    #[kithara::test(native)]
    fn live_output_is_the_public_pcm_intake() {
        let (mut output, handle) = start();

        write_second(&mut output);
        handle.stop();

        assert!(handle.status().segments > 0);
        assert!(playlist(&handle).contains("#EXT-X-ENDLIST\n"));
    }

    #[kithara::test(native)]
    fn dropping_the_output_finishes_the_stream() {
        let (mut output, handle) = start();
        write_second(&mut output);

        drop(output);
        handle.stop();

        assert!(!handle.status().is_live);
        assert!(playlist(&handle).contains("#EXT-X-ENDLIST\n"));
    }

    #[kithara::test(native)]
    fn an_intake_gap_marks_the_next_segment_discontinuous() {
        let (mut output, handle) = start();
        write_second(&mut output);
        output.write_stereo(consts::BROADCAST_SAMPLE_RATE, &[], &[]);
        write_second(&mut output);

        handle.stop();

        assert!(playlist(&handle).contains("#EXT-X-DISCONTINUITY\n"));
        assert_eq!(
            handle.status().dropped_samples,
            u64::try_from(consts::BROADCAST_SAMPLE_RATE * 2).expect("drop count fits")
        );
    }

    #[kithara::test(native)]
    fn stopping_twice_is_the_same_as_stopping_once() {
        let (mut output, handle) = start();
        write_second(&mut output);

        handle.stop();
        let after_first = handle.status();
        handle.stop();

        assert!(!after_first.is_live);
        assert_eq!(handle.status().segments, after_first.segments);
    }

    #[kithara::test(native, timeout(Long))]
    fn origin_defaults_to_loopback_and_lan_bind_counts_requests() {
        let (_out, lb) = start();
        let lb_s = lb.status();
        assert!(lb_s.bind_addr.ip().is_loopback() && lb_s.url.starts_with("http://127.0.0.1:"));
        assert_eq!(lb.bind_addr(), lb_s.bind_addr);

        let cfg = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
            .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
            .build();
        let (_lan_out, h) = Broadcast::start(cfg).expect("on air");
        let bound = h.bind_addr();
        assert!(bound.ip().is_unspecified() && h.status().served_requests == 0);
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bound.port())).expect("connect");
        stream
            .set_read_timeout(Some(TestBudget::Long.timeout(false)))
            .expect("timeout");
        stream
            .write_all(b"GET /master.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).expect("read");
        assert!(resp.starts_with(b"HTTP/1.1 200") && resp.windows(7).any(|w| w == b"#EXTM3U"));
        let s = h.status();
        assert!(s.served_requests >= 1 && s.active_listeners >= 1);
    }
}
