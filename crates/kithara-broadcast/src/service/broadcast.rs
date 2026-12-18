use std::{net::SocketAddr, num::NonZeroU32};

use kithara_bufpool::{HasPool, RingProd, SampleBuffer};
use kithara_output::LiveOutput;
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

/// Current public state of a broadcast.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BroadcastStatus {
    /// Master playlist URL.
    pub url: Arc<str>,
    /// The stream is still taking audio; `false` once the tail is a VOD
    /// playlist.
    pub is_live: bool,
    /// Interleaved PCM samples dropped at the bounded RT intake.
    pub dropped_samples: u64,
    /// Closed media segments published by the packager.
    pub segments: u64,
    /// Leading decoded PCM frames before this encoder's first input frame.
    /// The value comes from the native encoder and is refreshed on reconfigure.
    pub encoder_delay_frames: Option<u32>,
    /// Address the origin socket was bound to.
    pub bind_addr: SocketAddr,
    /// Distinct peers that fetched the origin inside the listener window.
    pub active_listeners: u32,
    /// Playlist and segment responses served since start.
    pub served_requests: u64,
    /// Latest origin or packager fault, when one has been recorded.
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

/// RT endpoint installed in the Host master-output group.
pub struct BroadcastOutput {
    control: Arc<Control>,
    spec: AudioSpec,
    formats: HeapProd<FormatChange>,
    pcm: RingProd<SampleBuffer>,
    wake: Wake,
    written_frames: u64,
}

impl BroadcastOutput {
    fn report_drop(&self, dropped: usize) {
        let dropped = u64::try_from(dropped).unwrap_or(u64::MAX);
        let mut total = self.control.dropped.load(Ordering::Relaxed);
        while let Err(current) = self.control.dropped.compare_exchange_weak(
            total,
            total.saturating_add(dropped),
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            total = current;
        }
    }
}

impl LiveOutput for BroadcastOutput {
    fn reconfigure(&mut self, spec: AudioSpec) {
        let Some(spec) = self.control.intake.format_boundary(self.spec, spec) else {
            return;
        };
        let change = FormatChange {
            spec,
            frame: self.written_frames,
        };
        if self
            .control
            .intake
            .reconfigure(&mut self.formats, change, ReconfigurePolicy::Finish)
        {
            self.spec = spec;
        }
        self.wake.defer();
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        let Some(guard) = self.control.intake.try_begin_write(frames) else {
            return;
        };
        let (pushed, dropped) = push_stereo_interleaved(&mut self.pcm, frames, left, right);
        if dropped > 0 {
            self.report_drop(dropped);
        }
        let pushed_frames = pushed / STEREO_CHANNELS;
        self.written_frames = self
            .written_frames
            .saturating_add(u64::try_from(pushed_frames).unwrap_or(u64::MAX));
        drop(guard);
        self.wake.defer();
    }
}

impl Drop for BroadcastOutput {
    fn drop(&mut self) {
        self.control.intake.finish();
        self.wake.defer();
    }
}

/// Live HLS origin entry point.
pub struct Broadcast;

impl Broadcast {
    /// Start one configured bounded packager and bind the origin before
    /// returning its output and handle.
    ///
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
        let control = Arc::new(Control {
            intake: LiveIntakeControl::new(),
            ..Control::default()
        });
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
        let bind_addr = match server::start(bind, Arc::clone(&origin), scope.token()) {
            Ok(addr) => addr,
            Err(error) => {
                scope.cancel();
                return Err(error);
            }
        };
        let url_addr = server::reachable_url_addr(bind_addr, server::resolve_lan_ip());
        let url: Arc<str> = Arc::from(server::format_master_url(url_addr));
        let task = match dispatcher.register(task_config, move |_| task) {
            Ok(task) => task,
            Err(error) => {
                scope.cancel();
                return Err(error.into());
            }
        };
        let output = BroadcastOutput {
            control: Arc::clone(&control),
            spec: AudioSpec::new(
                ChannelLayout::unspecified(channels),
                NonZeroU32::new(sample_rate).ok_or(BroadcastError::InvalidConfig {
                    field: "sample_rate",
                })?,
            ),
            formats: format_tx,
            pcm: pcm_tx,
            wake: wake.clone(),
            written_frames: 0,
        };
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
            url,
            bind_addr,
        };
        Ok((output, handle))
    }
}

/// Handle owning a live broadcast and its worker/origin lifecycle.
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
    task: TaskHandle,
    wake: Wake,
}

impl BroadcastHandle {
    /// What the origin is serving right now.
    #[must_use]
    pub fn status(&self) -> BroadcastStatus {
        let snapshot = self.origin.snapshot.load();
        BroadcastStatus {
            url: Arc::clone(&self.url),
            is_live: !snapshot.is_finished,
            segments: self.counters.segments.load(Ordering::Relaxed),
            dropped_samples: self.counters.dropped.load(Ordering::Relaxed),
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
            }
            Err(RecvTimeoutError::Disconnected) => {
                tracing::error!("the broadcast worker stopped without a completion report");
                self.scope.cancel();
            }
        }
    }

    /// Cancel token the broadcast's worker and origin run under.
    #[must_use]
    pub fn token(&self) -> CancelToken {
        self.scope.token()
    }

    /// Master playlist URL a player joins the stream at.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Address the origin socket was bound to.
    #[must_use]
    pub fn bind_addr(&self) -> SocketAddr {
        self.bind_addr
    }
}

impl Drop for BroadcastHandle {
    fn drop(&mut self) {
        self.control.intake.finish();
        self.scope.cancel();
        self.task.cancel();
        self.dispatcher.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, SocketAddr, TcpStream},
    };

    use kithara_output::LiveOutput;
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

    fn read_origin(stream: &mut TcpStream) -> Vec<u8> {
        let mut response = Vec::new();
        let mut buf = [0; 1024];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    response.extend_from_slice(&buf[..n]);
                    if response.windows(7).any(|window| window == b"#EXTM3U") {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(error) => panic!("read origin response: {error}"),
            }
        }
        response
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
        let (_output, loopback) = start();
        let lb_status = loopback.status();
        assert!(lb_status.bind_addr.ip().is_loopback());
        assert!(lb_status.url.starts_with("http://127.0.0.1:"));
        assert_eq!(loopback.bind_addr(), lb_status.bind_addr);

        let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
            .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
            .build();
        let (_lan_out, handle) = Broadcast::start(config).expect("on air");
        let bound = handle.bind_addr();
        assert!(bound.ip().is_unspecified());
        assert_eq!(handle.status().served_requests, 0);

        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, bound.port())).expect("connect");
        stream
            .set_read_timeout(Some(TestBudget::Long.timeout(false)))
            .expect("read timeout");
        stream
            .write_all(b"GET /master.m3u8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write");
        let response = read_origin(&mut stream);
        assert!(response.starts_with(b"HTTP/1.1 200"));
        assert!(response.windows(7).any(|window| window == b"#EXTM3U"));
        let status = handle.status();
        assert!(status.served_requests >= 1 && status.active_listeners >= 1);
    }
}
