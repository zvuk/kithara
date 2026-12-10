use std::{
    future::poll_fn,
    io::{self, Cursor, Read, Seek, SeekFrom},
    pin::pin,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
};

use kithara_decode::{
    Decoder, DecoderBackend, DecoderConfig, DecoderFactory as BackendFactory, DecoderSeekOutcome,
    GaplessMode, InputState, PrepareWait,
};
use kithara_platform::{
    sync::{Arc, Mutex, Notify},
    thread,
    time::{Duration, timeout},
    tokio::{
        runtime::{Builder, Handle},
        sync::mpsc as async_mpsc,
        task::{spawn_blocking_on, yield_runnable},
    },
};
use kithara_resampler::NoResamplerBackend;
use kithara_stream::{
    AudioCodec, ContainerFormat, MediaInfo, NotReadyCause, PendingReason, ReaderControl,
};
use kithara_test_fixtures::assets;
use kithara_test_utils::kithara;

use super::{
    rebuild::{PreparationWake, TestDecoder, produced_data, test_source},
    transition::incoming_plan,
};
use crate::{
    AudioSource, SourceEnd, TrackStep,
    pipeline::{
        decode::{
            DecoderGeneration,
            core::DecoderFactory,
            transition::{IncomingPrime, OutgoingFrontier},
            transition_promotion::preparation::IncomingPreparationRequest,
        },
        seek::ResumeTarget,
        source::core::OwnerPhase,
    },
    test_pools::pools,
};

struct GatedInput {
    input: Cursor<&'static [u8]>,
    blocked: Arc<AtomicBool>,
    dropped: Arc<Notify>,
    pending: PendingReason,
}

#[kithara::test(native, tokio)]
async fn incoming_local_progress_does_not_wait_for_busy_read_ahead() {
    let mut fixture = test_source(1).await;
    let frontier = OutgoingFrontier::Exact { frame: 0, rate: 1 };
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(incoming_plan().transition(), frontier)
            .is_none()
    );
    let target = fixture
        .source
        .decode
        .incoming_preparation(frontier)
        .expect("incoming target");
    let drops = Arc::new(Mutex::new(Vec::new()));
    let mut decoder = TestDecoder::new(99, drops.clone());
    decoder.advance_once = true;
    *decoder.input_state.lock() = InputState::Busy;
    let generation = DecoderGeneration::new(
        Box::new(decoder),
        None,
        0,
        None,
        None,
        GaplessMode::Disabled,
    );
    let control = ReaderControl::new(None);
    control.require_blocking();
    let (_requests, mut requested) = async_mpsc::channel(1);
    let prepared = timeout(
        Duration::from_secs(1),
        IncomingPreparationRequest { generation, target }.prepare_on(
            &Handle::current(),
            &control,
            &mut requested,
        ),
    )
    .await
    .expect("local progress requires no parser notification")
    .expect("live preparation")
    .expect("prepared incoming");
    assert!(prepared.generation.is_finished());
    assert_eq!(
        prepared.outcome.expect("prepared EOF"),
        IncomingPrime::Pending
    );
    drop(prepared.generation);
    assert_eq!(drops.lock().as_slice(), &[99]);
}

#[kithara::test(native, tokio)]
#[case::read_ahead_in_flight(InputState::Busy)]
#[case::idle(InputState::Idle)]
async fn incoming_completed_seek_prepares_output_without_another_parser_notification(
    #[case] input_state: InputState,
) {
    let mut fixture = test_source(1).await;
    let frontier = OutgoingFrontier::Exact { frame: 0, rate: 1 };
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(incoming_plan().transition(), frontier)
            .is_none()
    );
    let target = fixture
        .source
        .decode
        .incoming_preparation(frontier)
        .expect("incoming target");
    let drops = Arc::new(Mutex::new(Vec::new()));
    let mut decoder = TestDecoder::new(99, drops.clone());
    let landed = decoder.seek(Duration::ZERO).expect("settled seek result");
    decoder.defer_seek = true;
    *decoder.input_state.lock() = input_state;
    let settlement = decoder.settlement.clone();
    let preparations = decoder.preparations.clone();
    let mut generation = DecoderGeneration::new(
        Box::new(decoder),
        None,
        0,
        None,
        None,
        GaplessMode::Disabled,
    );
    assert!(matches!(
        generation.seek(Duration::ZERO, GaplessMode::Disabled),
        Ok(DecoderSeekOutcome::Pending(_))
    ));
    generation.trim_to(ResumeTarget::Position(Duration::ZERO));
    *settlement.lock() = Some(Ok(landed));

    let prepared = IncomingPreparationRequest { generation, target }.prepare(PrepareWait::Poll);
    assert_eq!(
        prepared.outcome.expect("settled seek advances"),
        IncomingPrime::Pending
    );
    assert!(
        prepared.generation.is_finished(),
        "the ready EOF must be consumed"
    );
    assert_eq!(preparations.load(Ordering::Acquire), 1);
    drop(prepared.generation);
    assert_eq!(drops.lock().as_slice(), &[99]);
}

impl Read for GatedInput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.blocked.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, self.pending));
        }
        self.input.read(bytes)
    }
}

impl Drop for GatedInput {
    fn drop(&mut self) {
        self.dropped.notify_one();
    }
}

impl Seek for GatedInput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.input.seek(position)
    }
}

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
#[case::busy_seek_retry(true, true)]
#[case::busy_chunk_retry(true, false)]
#[case::idle_seek_with_stale_retry(false, true)]
#[case::idle_chunk_with_stale_retry(false, false)]
fn native_retry_pass_respects_input_ownership(#[case] input_busy: bool, #[case] seeking: bool) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut fixture = test_source(1).await;
        let frontier = OutgoingFrontier::Exact { frame: 0, rate: 1 };
        assert!(
            fixture
                .source
                .decode
                .begin_incoming(incoming_plan().transition(), frontier)
                .is_none()
        );
        let target = fixture
            .source
            .decode
            .incoming_preparation(frontier)
            .expect("incoming target");
        let drops = Arc::new(Mutex::new(Vec::new()));
        let mut decoder = TestDecoder::new(99, drops.clone());
        let input_state = decoder.input_state.clone();
        *input_state.lock() = if input_busy {
            InputState::Busy
        } else {
            InputState::Idle
        };
        let counter = if seeking {
            decoder.defer_seek = true;
            decoder.pending_reason = PendingReason::Retry;
            assert!(matches!(
                decoder.seek(Duration::ZERO),
                Ok(DecoderSeekOutcome::Pending(PendingReason::Retry))
            ));
            decoder.seek_preparations.clone()
        } else {
            decoder.chunk_pending = Some(PendingReason::Retry);
            decoder.preparations.clone()
        };
        let request = IncomingPreparationRequest {
            generation: DecoderGeneration::new(
                Box::new(decoder),
                None,
                0,
                None,
                None,
                GaplessMode::Disabled,
            ),
            target,
        };
        let prepared = request.prepare(PrepareWait::Poll);
        if input_busy {
            assert_eq!(
                prepared
                    .outcome
                    .expect("busy native retry breaks immediately"),
                IncomingPrime::WaitingForInput
            );
            assert_eq!(
                counter.load(Ordering::Acquire),
                1,
                "busy native retry must not spin 8x in one pass"
            );
        } else {
            assert_eq!(
                prepared.outcome.expect("budgeted retry pass"),
                IncomingPrime::Advanced
            );
            assert_eq!(counter.load(Ordering::Acquire), 8);
        }
        counter.store(0, Ordering::Release);
        let control = ReaderControl::new(None);
        control.require_blocking();
        if !input_busy {
            control.set_pending(PendingReason::Retry);
        }
        let (_requests, mut requested) = async_mpsc::channel(1);
        let request = IncomingPreparationRequest {
            generation: prepared.generation,
            target,
        };
        let mut preparation = pin!(request.prepare_on(runtime.handle(), &control, &mut requested));
        let polled = poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await;
        let polled = if polled.is_pending() {
            assert_eq!(
                spawn_blocking_on(runtime.handle(), || 7)
                    .await
                    .expect("pool probe"),
                7
            );
            poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await
        } else {
            polled
        };
        if input_busy {
            assert!(
                polled.is_pending(),
                "a busy native retry pass must await input progress even after pending clears"
            );
            assert_eq!(counter.load(Ordering::Acquire), 1);
            assert!(drops.lock().is_empty());
            for _ in 0..5 {
                control.set_pending(PendingReason::Retry);
                assert!(
                    poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                assert_eq!(
                    spawn_blocking_on(runtime.handle(), || 7)
                        .await
                        .expect("pool probe"),
                    7
                );
            }
            assert_eq!(
                counter.load(Ordering::Acquire),
                1,
                "set_pending must not wake prepare_on for spurious blocking passes"
            );
            *input_state.lock() = InputState::Idle;
            control.notify_progress();
            let prepared = timeout(Duration::from_secs(2), preparation)
                .await
                .expect("progress wake completes preparation")
                .expect("open channel")
                .expect("decoder progress");
            assert_eq!(
                prepared.outcome.expect("resumed pass"),
                IncomingPrime::Advanced
            );
            assert_eq!(counter.load(Ordering::Acquire), 9);
            drop(prepared.generation);
        } else {
            let Poll::Ready(Some(Ok(prepared))) = polled else {
                panic!("idle decoder progress must publish even with stale Retry");
            };
            assert_eq!(
                prepared.outcome.expect("decoder progress"),
                IncomingPrime::Advanced
            );
            assert_eq!(counter.load(Ordering::Acquire), 8);
            drop(prepared.generation);
        }
        assert_eq!(drops.lock().as_slice(), &[99]);
    });
}

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
#[case::idle_zero_frame_budget(InputState::Idle)]
#[case::busy_native_read(InputState::Busy)]
fn zero_frame_budget_idle_pending_publishes_without_waiting_for_input(#[case] state: InputState) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut fixture = test_source(1).await;
        let frontier = OutgoingFrontier::Exact { frame: 0, rate: 1 };
        assert!(
            fixture
                .source
                .decode
                .begin_incoming(incoming_plan().transition(), frontier)
                .is_none()
        );
        let target = fixture
            .source
            .decode
            .incoming_preparation(frontier)
            .expect("incoming target");
        let drops = Arc::new(Mutex::new(Vec::new()));
        let mut decoder = TestDecoder::new(99, drops.clone());
        decoder.chunk_pending = Some(PendingReason::NotReady(NotReadyCause::SourcePending));
        *decoder.input_state.lock() = state;
        let preparations = decoder.preparations.clone();
        let request = IncomingPreparationRequest {
            generation: DecoderGeneration::new(
                Box::new(decoder),
                None,
                0,
                None,
                None,
                GaplessMode::Disabled,
            ),
            target,
        };
        let prepared = request.prepare(PrepareWait::Poll);
        let expected_prime = if state == InputState::Idle {
            IncomingPrime::Advanced
        } else {
            IncomingPrime::WaitingForInput
        };
        assert_eq!(prepared.outcome.expect("poll pass"), expected_prime);
        assert_eq!(preparations.load(Ordering::Acquire), 1);

        preparations.store(0, Ordering::Release);
        let control = ReaderControl::new(None);
        control.require_blocking();
        let (requests, mut requested) = async_mpsc::channel(1);
        let request = IncomingPreparationRequest {
            generation: prepared.generation,
            target,
        };
        let mut preparation = pin!(request.prepare_on(runtime.handle(), &control, &mut requested));
        let polled = poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await;
        let polled = if polled.is_pending() {
            assert_eq!(
                spawn_blocking_on(runtime.handle(), || 7)
                    .await
                    .expect("pool probe"),
                7
            );
            poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await
        } else {
            polled
        };
        if state == InputState::Idle {
            let Poll::Ready(Some(Ok(prepared))) = polled else {
                panic!("idle SourcePending after ZERO_FRAME_BUDGET must publish without waiting");
            };
            assert_eq!(
                prepared.outcome.expect("zero-frame budget pass"),
                IncomingPrime::Advanced
            );
            assert_eq!(preparations.load(Ordering::Acquire), 1);
            drop(prepared.generation);
        } else {
            assert!(polled.is_pending());
            assert_eq!(preparations.load(Ordering::Acquire), 1);
            assert!(drops.lock().is_empty());
            drop(requests);
            assert!(
                timeout(Duration::from_secs(2), preparation)
                    .await
                    .expect("dropped request channel exits")
                    .is_none()
            );
        }
        assert_eq!(drops.lock().as_slice(), &[99]);
    });
}

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
fn abandoned_incoming_preparation_exits_without_extra_blocking_pass() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut fixture = test_source(1).await;
        let frontier = OutgoingFrontier::Exact { frame: 0, rate: 1 };
        assert!(
            fixture
                .source
                .decode
                .begin_incoming(incoming_plan().transition(), frontier)
                .is_none()
        );
        let target = fixture
            .source
            .decode
            .incoming_preparation(frontier)
            .expect("incoming target");

        let drops = Arc::new(Mutex::new(Vec::new()));
        let decoder = TestDecoder::new(99, drops.clone());
        let preparations = decoder.preparations.clone();
        let control = ReaderControl::new(None);
        control.require_blocking();
        let (requests, mut requested) = async_mpsc::channel(1);
        drop(requests);
        let request = IncomingPreparationRequest {
            generation: DecoderGeneration::new(
                Box::new(decoder),
                None,
                0,
                None,
                None,
                GaplessMode::Disabled,
            ),
            target,
        };
        let result = timeout(
            Duration::from_secs(2),
            request.prepare_on(runtime.handle(), &control, &mut requested),
        )
        .await
        .expect("closed request channel exits immediately");
        assert!(result.is_none());
        assert_eq!(preparations.load(Ordering::Acquire), 0);
        assert_eq!(drops.lock().as_slice(), &[99]);

        let loop_drops = Arc::new(Mutex::new(Vec::new()));
        for iteration in 0..8_u64 {
            let mut decoder = TestDecoder::new(iteration, loop_drops.clone());
            decoder.chunk_pending = Some(PendingReason::Retry);
            *decoder.input_state.lock() = InputState::Busy;
            let preparations = decoder.preparations.clone();
            let control = ReaderControl::new(None);
            control.require_blocking();
            let (requests, mut requested) = async_mpsc::channel(1);
            let request = IncomingPreparationRequest {
                generation: DecoderGeneration::new(
                    Box::new(decoder),
                    None,
                    0,
                    None,
                    None,
                    GaplessMode::Disabled,
                ),
                target,
            };
            let mut preparation =
                pin!(request.prepare_on(runtime.handle(), &control, &mut requested));
            let polled = poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await;
            assert!(polled.is_pending());
            assert_eq!(
                spawn_blocking_on(runtime.handle(), || 7)
                    .await
                    .expect("pool probe"),
                7
            );
            let polled = poll_fn(|cx| Poll::Ready(preparation.as_mut().poll(cx))).await;
            assert!(polled.is_pending());
            assert_eq!(preparations.load(Ordering::Acquire), 1);

            control.notify_progress();
            drop(requests);
            let result = timeout(Duration::from_secs(2), preparation)
                .await
                .expect("biased select exits immediately when requests closes");
            assert!(result.is_none());
            assert_eq!(
                preparations.load(Ordering::Acquire),
                1,
                "abandoned transition must not dispatch an extra blocking pass"
            );
        }
        assert_eq!(loop_drops.lock().as_slice(), &[0, 1, 2, 3, 4, 5, 6, 7]);
    });
}

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
#[case::resume(false, false)]
#[case::cancel(true, false)]
#[case::retry_cancel(true, true)]
fn incoming_packet_wait_releases_the_single_blocking_thread(
    #[case] cancel: bool,
    #[case] retry: bool,
) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut fixture = test_source(1).await;
        let wake = PreparationWake::install(&mut fixture.source);
        let blocked = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(Notify::default());
        let input_control = Arc::new(Mutex::new(None::<ReaderControl>));
        let factory_blocked = blocked.clone();
        let factory_dropped = dropped.clone();
        let factory_control = input_control.clone();
        fixture.source.factory = DecoderFactory::new(
            move |reader, _, _| {
                let control = reader.control();
                *factory_control.lock() = Some(control.clone());
                let input = GatedInput {
                    input: Cursor::new(assets::fixed_constant_wav_cd_half_44100().bytes()),
                    blocked: factory_blocked.clone(),
                    dropped: factory_dropped.clone(),
                    pending: if retry {
                        PendingReason::Retry
                    } else {
                        PendingReason::NotReady(NotReadyCause::SourcePending)
                    },
                };
                let config = DecoderConfig::<NoResamplerBackend, _>::builder()
                    .backend(DecoderBackend::Symphonia)
                    .pools(pools())
                    .reader_control(control)
                    .gapless(false)
                    .build();
                let decoder = BackendFactory::create_with_probe(input, Some("wav"), config)?;
                factory_blocked.store(true, Ordering::Release);
                Ok(decoder)
            },
            None,
        );
        let rate = fixture.source.decode.output_spec().sample_rate;
        fixture
            .source
            .resume
            .commit_source_end(SourceEnd::new(20_000, rate));
        let plan = incoming_plan();
        let transition = plan.transition();
        fixture.control.set_exact_plan(plan);
        fixture.control.set_exact_reader_ready();
        fixture.source.prepare_deferred();
        timeout(Duration::from_secs(2), async {
            loop {
                let notified = wake.notified();
                fixture.source.prepare_deferred();
                let pending = input_control
                    .lock()
                    .as_ref()
                    .is_some_and(|control| control.pending_reason().is_some());
                if pending {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("native parser must reach the gated WAV suffix");
        assert!(blocked.load(Ordering::Acquire));
        let available = timeout(
            Duration::from_secs(1),
            spawn_blocking_on(runtime.handle(), || 7),
        )
        .await;
        let cancelled = if cancel && available.is_ok() {
            assert!(fixture.source.decode.poll_incoming_build().is_none());
            fixture.source.abandon_incoming();
            Some(timeout(Duration::from_secs(1), dropped.notified()).await)
        } else {
            None
        };
        blocked.store(false, Ordering::Release);
        input_control
            .lock()
            .as_ref()
            .expect("opened native input")
            .notify();
        assert_eq!(
            available
                .expect("native packet waiting must release the blocking pool slot")
                .expect("probe job"),
            7
        );
        if let Some(cancelled) = cancelled {
            cancelled.expect("abandoning incoming preparation must retire its blocked reader");
            assert!(
                input_control
                    .lock()
                    .as_ref()
                    .expect("reader control")
                    .is_cancelled()
            );
            assert_eq!(fixture.control.aborted_transition(), Some(transition));
            return;
        }
        let mut generation = timeout(Duration::from_secs(2), async {
            loop {
                let notified = wake.notified();
                if let Some((completed, result)) = fixture.source.decode.poll_incoming_build() {
                    assert_eq!(completed, transition);
                    let prepared = result.expect("incoming preparation resumes");
                    assert!(prepared.outcome.is_ok());
                    if prepared
                        .generation
                        .staged_span()
                        .is_some_and(|(_, end, _)| end >= 20_000)
                    {
                        return prepared.generation;
                    }
                    assert!(
                        fixture
                            .source
                            .decode
                            .install_incoming(transition, prepared.generation)
                            .is_none()
                    );
                    fixture
                        .source
                        .decode
                        .prime_incoming(OutgoingFrontier::Exact {
                            frame: 20_000,
                            rate: rate.get(),
                        });
                }
                notified.await;
            }
        })
        .await
        .expect("released input must resume incoming PCM");
        let mut end = 0;
        while let Some(chunk) = generation.pop_staged() {
            assert_eq!(chunk.meta.frame_offset, end);
            assert!(chunk.samples.iter().all(|sample| *sample == 0.5));
            end += u64::from(chunk.meta.frames);
        }
        assert!(
            end >= 20_000,
            "PCM must cross the gated suffix without a gap"
        );
    });
}

#[kithara::test(native, flash(false), timeout(Duration::from_secs(10)))]
#[case::one(1)]
#[case::four(4)]
fn incoming_transitions_release_the_single_blocking_thread(#[case] count: usize) {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("single-slot runtime");
    runtime.block_on(async {
        let mut sources = Vec::new();
        for _ in 0..count {
            let mut fixture = test_source(1).await;
            let wake = PreparationWake::install(&mut fixture.source);
            fixture.control.set_exact_plan(incoming_plan());
            fixture.control.set_exact_reader_ready();
            fixture.source.prepare_deferred();
            let prepared = timeout(Duration::from_secs(1), wake.notified()).await;
            sources.push(fixture.source);
            if prepared.is_err() {
                drop(sources);
                panic!("incoming construction must complete on the single pool slot");
            }
            let source = sources.last_mut().expect("retained source");
            let (transition, prepared) = source
                .decode
                .poll_incoming_build()
                .expect("completion must be published before its wake");
            let prepared = prepared.expect("incoming generation must build");
            assert!(
                source
                    .decode
                    .install_incoming(transition, prepared.generation)
                    .is_none()
            );
            assert!(source.decode.incoming_is_priming(transition));
            let available = timeout(
                Duration::from_secs(1),
                spawn_blocking_on(runtime.handle(), || 7),
            )
            .await;
            if available.is_err() {
                drop(sources);
                panic!("a retained incoming transition must release the blocking pool slot");
            }
            assert_eq!(
                available.expect("pool slot available").expect("probe job"),
                7
            );
        }
        drop(sources);
    });
}

struct PrefixGatedInput {
    input: Cursor<&'static [u8]>,
    gate_byte: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl Read for PrefixGatedInput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let pos = usize::try_from(self.input.position()).unwrap_or(usize::MAX);
        let gate = self.gate_byte.load(Ordering::Acquire);
        if pos >= gate {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                PendingReason::NotReady(NotReadyCause::SourcePending),
            ));
        }
        let max_len = gate.saturating_sub(pos);
        let len = bytes.len().min(max_len);
        self.input.read(&mut bytes[..len])
    }
}

impl Seek for PrefixGatedInput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.input.seek(position)
    }
}

impl Drop for PrefixGatedInput {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

fn wav_data_offset(bytes: &[u8]) -> usize {
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().expect("chunk len"));
        if &bytes[offset..offset + 4] == b"data" {
            return offset + 8;
        }
        let len = usize::try_from(len).expect("chunk size");
        offset += 8 + len + (len & 1);
    }
    panic!("WAV fixture has no data chunk");
}

fn wav_media_info() -> MediaInfo {
    MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build()
}

fn open_gated_wav_decoder(
    wav_bytes: &'static [u8],
    gate_byte: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    control: ReaderControl,
) -> Box<dyn Decoder> {
    let input = PrefixGatedInput {
        input: Cursor::new(wav_bytes),
        gate_byte,
        dropped,
    };
    let config = DecoderConfig::<NoResamplerBackend, _>::builder()
        .backend(DecoderBackend::Symphonia)
        .pools(pools())
        .reader_control(control)
        .gapless(false)
        .build();
    BackendFactory::create_with_probe(input, Some("wav"), config).expect("symphonia WAV decoder")
}

#[kithara::hang_watchdog]
async fn next_produced_chunk(
    source: &mut crate::pipeline::source::core::StreamAudioSource<super::rebuild::TestStream>,
) -> kithara_signal::AudioChunk {
    loop {
        hang_tick!();
        source.prepare_deferred();
        match source.step_track() {
            TrackStep::Produced(fetch) => return produced_data(fetch),
            TrackStep::StateChanged | TrackStep::Blocked(_) => {}
            TrackStep::Eof => panic!("unexpected EOF"),
            TrackStep::Failed(failure) => panic!("unexpected track failure: {failure:?}"),
        }
        yield_runnable().await;
        thread::yield_runnable();
    }
}

#[kithara::hang_watchdog]
async fn drive_source_change_until_settled(
    source: &mut crate::pipeline::source::core::StreamAudioSource<super::rebuild::TestStream>,
) {
    loop {
        hang_tick!();
        source.prepare_deferred();
        if !matches!(
            source.phase,
            OwnerPhase::Changing(_) | OwnerPhase::Seeking { .. }
        ) {
            return;
        }
        yield_runnable().await;
        thread::yield_runnable();
    }
}

#[kithara::hang_watchdog]
async fn wait_for_dropped(dropped: &AtomicBool, label: &str) {
    while !dropped.load(Ordering::Acquire) {
        hang_tick!();
        yield_runnable().await;
        thread::yield_runnable();
    }
    assert!(dropped.load(Ordering::Acquire), "{label}");
}

#[kithara::hang_watchdog]
async fn wait_source_pending(
    source: &mut crate::pipeline::source::core::StreamAudioSource<super::rebuild::TestStream>,
    control: &ReaderControl,
) {
    while control.pending_reason() != Some(PendingReason::NotReady(NotReadyCause::SourcePending)) {
        hang_tick!();
        source.prepare_deferred();
        yield_runnable().await;
        thread::yield_runnable();
    }
}

#[kithara::hang_watchdog]
async fn wait_prepare_parked<T>(
    mut future: std::pin::Pin<&mut impl Future<Output = T>>,
    control: &ReaderControl,
) {
    loop {
        hang_tick!();
        let polled = poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await;
        assert!(
            polled.is_pending(),
            "target > ready backlog must stay pending on withheld packet 3"
        );
        if control.pending_reason() == Some(PendingReason::NotReady(NotReadyCause::SourcePending)) {
            return;
        }
        yield_runnable().await;
        thread::yield_runnable();
    }
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)))]
async fn held_packet2_seek_replaces_retired_reader_preserving_target_and_origins() {
    const PACKET_BYTES: usize = 1_152 * 8;

    let wav_bytes = assets::fixed_constant_wav_cd_half_44100().bytes();
    let gate_limit = wav_data_offset(wav_bytes) + PACKET_BYTES + 128;

    let mut fixture = test_source(1).await;
    *fixture.control.media_info.lock() = Some(wav_media_info());
    let wake = PreparationWake::install(&mut fixture.source);

    let old_gate = Arc::new(AtomicUsize::new(gate_limit));
    let old_dropped = Arc::new(AtomicBool::new(false));
    let old_control = ReaderControl::new(None);
    old_control.set_worker_wake(wake);
    let initial_decoder = open_gated_wav_decoder(
        wav_bytes,
        old_gate.clone(),
        old_dropped.clone(),
        old_control.clone(),
    );
    drop(fixture.source.decode.replace_active(DecoderGeneration::new(
        initial_decoder,
        Some(wav_media_info()),
        0,
        None,
        None,
        GaplessMode::Disabled,
    )));

    let factory_calls = Arc::new(AtomicUsize::new(0));
    let factory_calls_ref = factory_calls.clone();
    fixture.source.factory = DecoderFactory::new(
        move |reader, _, _| {
            factory_calls_ref.fetch_add(1, Ordering::AcqRel);
            let control = reader.control();
            let config = DecoderConfig::<NoResamplerBackend, _>::builder()
                .backend(DecoderBackend::Symphonia)
                .pools(pools())
                .reader_control(control)
                .gapless(false)
                .build();
            BackendFactory::create_with_probe(Cursor::new(wav_bytes), Some("wav"), config)
        },
        Some(wav_media_info()),
    );

    let first = next_produced_chunk(&mut fixture.source).await;
    assert_eq!(first.meta.frame_offset, 0);
    assert!(first.samples.iter().all(|sample| *sample == 0.5));
    let visible_origin = fixture.source.decode.active().visible_origin();
    let media_origin = fixture.source.decode.media_origin();
    assert_eq!(visible_origin, Some(Duration::ZERO));
    assert_eq!(media_origin, Some(Duration::ZERO));

    wait_source_pending(&mut fixture.source, &old_control).await;

    // Seek while packet 2 remains held without ever releasing old_gate.
    fixture
        .source
        .seek(Duration::from_millis(250))
        .expect("seek admission with held packet 2");
    drive_source_change_until_settled(&mut fixture.source).await;

    wait_for_dropped(&old_dropped, "old input drops after retirement").await;
    assert!(old_control.is_cancelled());
    assert_eq!(old_gate.load(Ordering::Acquire), gate_limit);
    assert_eq!(factory_calls.load(Ordering::Acquire), 1);
    assert_eq!(
        fixture.source.decode.active().visible_origin(),
        visible_origin
    );
    assert_eq!(fixture.source.decode.media_origin(), media_origin);

    let post_seek = next_produced_chunk(&mut fixture.source).await;
    assert!(
        post_seek.meta.frame_offset >= 11_000,
        "post-seek PCM must start near 250ms, got offset={}",
        post_seek.meta.frame_offset
    );
    assert!(post_seek.samples.iter().all(|sample| *sample == 0.5));

    // A second seek on the healthy replacement generation completes in-place with 0 recreations.
    fixture
        .source
        .seek(Duration::from_millis(100))
        .expect("healthy seek admission");
    drive_source_change_until_settled(&mut fixture.source).await;
    assert_eq!(factory_calls.load(Ordering::Acquire), 1);

    let in_place = next_produced_chunk(&mut fixture.source).await;
    assert!(
        in_place.meta.frame_offset >= 4_400 && in_place.meta.frame_offset < 11_000,
        "in-place seek must start near 100ms, got offset={}",
        in_place.meta.frame_offset
    );
    assert!(in_place.samples.iter().all(|sample| *sample == 0.5));
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)))]
async fn incoming_ready_backlog_advances_while_later_packet_is_withheld() {
    const PACKET_BYTES: usize = 1_152 * 8;

    let wav_bytes = assets::fixed_constant_wav_cd_half_44100().bytes();
    let two_packet_gate = wav_data_offset(wav_bytes) + 2 * PACKET_BYTES + 128;

    let mut fixture = test_source(1).await;
    let dummy_gate = Arc::new(AtomicUsize::new(usize::MAX));
    let dummy_drop = Arc::new(AtomicBool::new(false));
    let dummy_control = ReaderControl::new(None);
    let active_wav = open_gated_wav_decoder(wav_bytes, dummy_gate, dummy_drop, dummy_control);
    drop(fixture.source.decode.replace_active(DecoderGeneration::new(
        active_wav,
        Some(wav_media_info()),
        0,
        None,
        None,
        GaplessMode::Disabled,
    )));

    // Case A: target needs 100 + 1764 = 1864 frames (< 2304 in packets 0..2), so prepare_on
    // must consume the 2 ready packets and reach IncomingPrime::Ready while packet 3 is withheld.
    let frontier_ready = OutgoingFrontier::Exact {
        frame: 100,
        rate: 44_100,
    };
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(incoming_plan().transition(), frontier_ready)
            .is_none()
    );
    let target_ready = fixture
        .source
        .decode
        .incoming_preparation(frontier_ready)
        .expect("incoming ready target");

    let gate_a = Arc::new(AtomicUsize::new(two_packet_gate));
    let dropped_a = Arc::new(AtomicBool::new(false));
    let control_a = ReaderControl::new(None);
    control_a.require_blocking();
    let incoming_a = open_gated_wav_decoder(
        wav_bytes,
        gate_a.clone(),
        dropped_a.clone(),
        control_a.clone(),
    );

    let (_req_tx_a, mut req_rx_a) = async_mpsc::channel(1);
    let request_a = IncomingPreparationRequest {
        generation: DecoderGeneration::new(
            incoming_a,
            Some(wav_media_info()),
            0,
            None,
            None,
            GaplessMode::Disabled,
        ),
        target: target_ready,
    };
    let handle = Handle::current();
    let prepared_a = request_a
        .prepare_on(&handle, &control_a, &mut req_rx_a)
        .await
        .expect("open request channel")
        .expect("incoming ready outcome");
    assert_eq!(
        prepared_a.outcome.expect("ready prime"),
        IncomingPrime::Ready
    );
    assert_eq!(gate_a.load(Ordering::Acquire), two_packet_gate);
    drop(prepared_a.generation);
    wait_for_dropped(
        &dropped_a,
        "case A input drops without lifting packet 3 gate",
    )
    .await;

    // Case B: target needs 20_000 frames (> 2304 in ready packets), so prepare_on drains ready
    // packets, parks on withheld packet 3, and exits cleanly when abandoned without releasing gate.
    fixture.source.decode.discard_incoming();
    let frontier_park = OutgoingFrontier::Exact {
        frame: 20_000,
        rate: 44_100,
    };
    assert!(
        fixture
            .source
            .decode
            .begin_incoming(incoming_plan().transition(), frontier_park)
            .is_none()
    );
    let target_park = fixture
        .source
        .decode
        .incoming_preparation(frontier_park)
        .expect("incoming parked target");

    let gate_b = Arc::new(AtomicUsize::new(two_packet_gate));
    let dropped_b = Arc::new(AtomicBool::new(false));
    let control_b = ReaderControl::new(None);
    control_b.require_blocking();
    let incoming_b = open_gated_wav_decoder(
        wav_bytes,
        gate_b.clone(),
        dropped_b.clone(),
        control_b.clone(),
    );

    let (req_tx_b, mut req_rx_b) = async_mpsc::channel(1);
    let request_b = IncomingPreparationRequest {
        generation: DecoderGeneration::new(
            incoming_b,
            Some(wav_media_info()),
            0,
            None,
            None,
            GaplessMode::Disabled,
        ),
        target: target_park,
    };
    let mut prep_b = pin!(request_b.prepare_on(&handle, &control_b, &mut req_rx_b));
    wait_prepare_parked(prep_b.as_mut(), &control_b).await;

    drop(req_tx_b);
    let abandoned = prep_b.await;
    assert!(abandoned.is_none());
    wait_for_dropped(
        &dropped_b,
        "case B input drops without lifting packet 3 gate",
    )
    .await;
    assert_eq!(gate_b.load(Ordering::Acquire), two_packet_gate);
}
