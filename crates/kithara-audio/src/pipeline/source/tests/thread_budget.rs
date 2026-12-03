use std::{
    future::poll_fn,
    io::{self, Cursor, Read, Seek, SeekFrom},
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    task::Poll,
};

use kithara_decode::{
    Decoder, DecoderBackend, DecoderConfig, DecoderFactory as BackendFactory, DecoderSeekOutcome,
    GaplessMode, PrepareWait,
};
use kithara_platform::{
    sync::{Arc, Mutex, Notify},
    time::{Duration, timeout},
    tokio::{runtime::Builder, sync::mpsc as async_mpsc, task::spawn_blocking_on},
};
use kithara_resampler::NoResamplerBackend;
use kithara_stream::{NotReadyCause, PendingReason, ReaderControl};
use kithara_test_fixtures::assets;
use kithara_test_utils::kithara;

use super::{
    rebuild::{PreparationWake, TestDecoder, test_source},
    transition::incoming_plan,
};
use crate::{
    AudioSource, SourceEnd,
    pipeline::decode::{
        DecoderGeneration,
        core::DecoderFactory,
        transition::{IncomingPrime, OutgoingFrontier},
        transition_promotion::preparation::IncomingPreparationRequest,
    },
    test_pools::pools,
};

struct GatedInput {
    input: Cursor<&'static [u8]>,
    blocked: Arc<AtomicBool>,
    dropped: Arc<Notify>,
    pending: PendingReason,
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
#[case::input_wait(true)]
#[case::decoder_progress(false)]
fn native_retry_pass_respects_input_ownership(#[case] input_wait: bool) {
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
        decoder.defer_seek = true;
        decoder.pending_reason = PendingReason::Retry;
        assert!(matches!(
            decoder.seek(Duration::ZERO),
            Ok(DecoderSeekOutcome::Pending(PendingReason::Retry))
        ));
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
        assert_eq!(
            prepared.outcome.expect("budgeted retry pass"),
            IncomingPrime::Advanced
        );
        let control = ReaderControl::new(None);
        control.require_blocking();
        if input_wait {
            control.set_pending(PendingReason::Retry);
            control.wait_for_progress().await;
        }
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
        if input_wait {
            assert!(
                polled.is_pending(),
                "a completed retry pass must await input progress"
            );
            assert!(drops.lock().is_empty());
            drop(requests);
            assert!(preparation.await.is_none());
        } else {
            let Poll::Ready(Some(Ok(prepared))) = polled else {
                panic!("decoder progress must publish without an input wake");
            };
            assert_eq!(
                prepared.outcome.expect("decoder progress"),
                IncomingPrime::Advanced
            );
            drop(prepared.generation);
        }
        assert_eq!(drops.lock().as_slice(), &[99]);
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
