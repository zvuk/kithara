use std::io::SeekFrom;

use kithara_decode::{DecodeError, DecodeResult, DecoderSeekOutcome, InputState};
use kithara_platform::sync::{mpsc, mpsc::TryRecvError};
use kithara_stream::{PendingReason, ReaderControl, SourcePhase, StreamType};

use super::core::{OwnerPhase, StreamAudioSource};
use crate::{
    AudioEvent, DecoderChangeCause, SeekOutcome,
    pipeline::{
        decode::{
            DecoderGeneration,
            format::{FormatDecision, detect},
        },
        rebuild::{RecreateCause, RecreateState},
        seek::ResumeTarget,
    },
};

pub(super) enum SourceCommand {
    Seek(ResumeTarget),
    Rate {
        target: ResumeTarget,
        apply_seek: bool,
    },
    Recreate {
        recreate: RecreateState,
        landing: Option<ResumeTarget>,
        apply_seek: bool,
    },
}

impl SourceCommand {
    pub(super) const fn applies_seek(&self) -> bool {
        match self {
            Self::Seek(_) => true,
            Self::Rate { apply_seek, .. } | Self::Recreate { apply_seek, .. } => *apply_seek,
        }
    }

    pub(super) const fn target(&self) -> Option<ResumeTarget> {
        match self {
            Self::Seek(target) | Self::Rate { target, .. } => Some(*target),
            Self::Recreate { landing, .. } => *landing,
        }
    }
}

type Replacement = DecodeResult<(DecoderGeneration, Option<DecoderSeekOutcome>, RecreateCause)>;

/// The completion receiver and cancellation control of one replacement build.
struct InFlight {
    completion: mpsc::Receiver<Replacement>,
    control: ReaderControl,
}

enum ChangeWork {
    Releasing,
    ReleasingReplacement,
    Building(InFlight),
    Retiring(InFlight),
    ReleasingSuperseded(Box<DecoderGeneration>),
}

pub(super) struct SourceChange {
    pub(super) command: SourceCommand,
    work: ChangeWork,
}

impl<T: StreamType> StreamAudioSource<T> {
    pub(super) fn cancel_source_change(&self) {
        if let OwnerPhase::Changing(SourceChange {
            work: ChangeWork::Building(in_flight) | ChangeWork::Retiring(in_flight),
            ..
        }) = &self.phase
        {
            in_flight.control.cancel();
        }
    }

    fn commit_source_replacement(
        &mut self,
        mut generation: DecoderGeneration,
        cause: RecreateCause,
        landing: Option<ResumeTarget>,
    ) -> DecodeResult<()> {
        if landing.is_some() && generation.media_info() == self.decode.active().media_info() {
            generation.retain_media_origin(self.decode.active().media_origin());
            generation.retain_visible_origin(
                self.decode.active().visible_origin(),
                self.decode.active().comparison_base(),
            );
        } else {
            generation.seal_visible_origin(self.decode.gapless_mode());
        }
        let old_spec = self.decode.output_spec();
        self.decode.prepare_replacement_profile(generation.spec());
        if let Some(error) = self.decode.take_stage_error() {
            return Err(error);
        }
        drop(self.decode.replace_active(generation));
        self.decode.reset();
        self.resume.clear();
        self.waiting_for_source = false;
        if let Some(ResumeTarget::Source(landing)) = landing {
            self.resume.rebase(landing);
        }
        let new_spec = self.decode.output_spec();
        if old_spec != new_spec {
            self.emit.enqueue(AudioEvent::FormatChanged {
                old: old_spec,
                new: new_spec,
            });
        }
        self.publish_generation(match cause {
            RecreateCause::FormatBoundary => DecoderChangeCause::FormatBoundary,
            RecreateCause::HostRateChange => DecoderChangeCause::HostRateChange,
            RecreateCause::VariantSwitch => DecoderChangeCause::VariantSwitch,
        });
        Ok(())
    }

    pub(super) fn drive_source_change(&mut self) -> DecodeResult<Option<SeekOutcome>> {
        let OwnerPhase::Changing(mut change) =
            std::mem::replace(&mut self.phase, OwnerPhase::Decoding)
        else {
            return Err(DecodeError::InvalidData {
                detail: "source change has no retained operation",
            });
        };
        let seek_target = change
            .command
            .target()
            .filter(|_| change.command.applies_seek());
        let result = (|| loop {
            if self.shared_stream.phase() == SourcePhase::Cancelled {
                if let ChangeWork::Building(in_flight) | ChangeWork::Retiring(in_flight) =
                    &change.work
                {
                    in_flight.control.cancel();
                }
                return Err(DecodeError::Interrupted);
            }
            match change.work {
                ChangeWork::Releasing | ChangeWork::ReleasingReplacement => {
                    let reuse_idle = matches!(change.work, ChangeWork::Releasing);
                    match self.decode.release_input() {
                        InputState::Busy | InputState::Retiring => {
                            self.phase = OwnerPhase::Changing(change);
                            return Ok(None);
                        }
                        InputState::Idle
                            if reuse_idle && matches!(change.command, SourceCommand::Seek(_)) =>
                        {
                            let SourceCommand::Seek(target) = change.command else {
                                unreachable!()
                            };
                            return self.seek_released_input(target).map(Some);
                        }
                        InputState::Idle | InputState::Retired => {}
                    }
                    let (completion, control) = self.start_source_replacement(&change.command);
                    change.work = ChangeWork::Building(InFlight {
                        completion,
                        control,
                    });
                    self.phase = OwnerPhase::Changing(change);
                    return Ok(None);
                }
                ChangeWork::Retiring(in_flight) => match in_flight.completion.try_recv() {
                    Ok(result) => {
                        change.work = match result {
                            Ok((generation, ..)) => {
                                ChangeWork::ReleasingSuperseded(Box::new(generation))
                            }
                            Err(_) => ChangeWork::ReleasingReplacement,
                        };
                    }
                    Err(TryRecvError::Empty) => {
                        change.work = ChangeWork::Retiring(in_flight);
                        self.phase = OwnerPhase::Changing(change);
                        return Ok(None);
                    }
                    Err(_) => {
                        return Err(DecodeError::InvalidData {
                            detail: "retiring source construction channel closed",
                        });
                    }
                },
                ChangeWork::ReleasingSuperseded(mut generation) => {
                    match generation.decoder_mut().release_input() {
                        InputState::Busy | InputState::Retiring => {
                            change.work = ChangeWork::ReleasingSuperseded(generation);
                            self.phase = OwnerPhase::Changing(change);
                            return Ok(None);
                        }
                        InputState::Idle | InputState::Retired => {
                            drop(generation);
                            change.work = ChangeWork::ReleasingReplacement;
                        }
                    }
                }
                ChangeWork::Building(in_flight) => {
                    let result = match in_flight.completion.try_recv() {
                        Ok(result) => result,
                        Err(TryRecvError::Empty) => {
                            change.work = ChangeWork::Building(in_flight);
                            self.phase = OwnerPhase::Changing(change);
                            return Ok(None);
                        }
                        Err(_) => {
                            return Err(DecodeError::InvalidData {
                                detail: "source construction channel closed",
                            });
                        }
                    };
                    let (generation, outcome, cause) = result?;
                    if in_flight.control.is_cancelled() {
                        drop(generation);
                        return Err(DecodeError::Interrupted);
                    }
                    self.commit_source_replacement(generation, cause, change.command.target())?;
                    if change.command.applies_seek() {
                        let target = change.command.target().ok_or(DecodeError::InvalidData {
                            detail: "source seek replacement lost its target",
                        })?;
                        let outcome = outcome.ok_or(DecodeError::InvalidData {
                            detail: "source seek replacement has no settlement",
                        })?;
                        return self.accept_seek_outcome(target, outcome).map(Some);
                    }
                    self.phase = if self.decode.active().is_finished() {
                        OwnerPhase::AtEof
                    } else {
                        OwnerPhase::Decoding
                    };
                    return Ok(None);
                }
            }
        })();
        if result.is_err()
            && !matches!(self.phase, OwnerPhase::Failed { .. })
            && let Some(target) = seek_target
        {
            self.phase = OwnerPhase::Seeking {
                target,
                reason: PendingReason::Retry,
            };
        }
        result
    }

    pub(super) fn request_source_change(
        &mut self,
        command: SourceCommand,
    ) -> DecodeResult<Option<SeekOutcome>> {
        let work = match std::mem::replace(&mut self.phase, OwnerPhase::Decoding) {
            OwnerPhase::Changing(SourceChange { work, .. }) => match work {
                ChangeWork::Building(in_flight) | ChangeWork::Retiring(in_flight) => {
                    in_flight.control.cancel();
                    ChangeWork::Retiring(in_flight)
                }
                work @ (ChangeWork::Releasing
                | ChangeWork::ReleasingReplacement
                | ChangeWork::ReleasingSuperseded(_)) => work,
            },
            _ => {
                if matches!(command, SourceCommand::Seek(_)) {
                    ChangeWork::Releasing
                } else {
                    ChangeWork::ReleasingReplacement
                }
            }
        };
        self.phase = OwnerPhase::Changing(SourceChange { command, work });
        self.drive_source_change()
    }

    fn seek_released_input(&mut self, target: ResumeTarget) -> DecodeResult<SeekOutcome> {
        let position = DecodeResult::from(target)?;
        if let Some(duration) = self
            .decode
            .active()
            .visible_origin()
            .and_then(|origin| origin.checked_add(self.playhead.duration()?))
            .filter(|endpoint| position >= *endpoint)
        {
            self.decode.notify_seek();
            return self.accept_seek_outcome(target, DecoderSeekOutcome::PastEof { duration });
        }
        self.shared_stream
            .seek_time_anchor(position)
            .map_err(|source| DecodeError::Io { source })?;
        if let FormatDecision::Recreate(recreate) =
            detect(&self.shared_stream, self.decode.active())
        {
            self.request_source_change(SourceCommand::Recreate {
                recreate,
                landing: Some(target),
                apply_seek: true,
            })?;
            return Ok(SeekOutcome::Pending {
                target: position,
                reason: PendingReason::Retry,
            });
        }
        if let Some(len) = self.shared_stream.len() {
            self.decode
                .update_len(len.saturating_sub(self.decode.active().base_offset()));
        }
        let outcome = match target {
            ResumeTarget::Render(_) => self.decode.seek_for_render(position)?,
            ResumeTarget::Position(_) | ResumeTarget::Source(_) => self.decode.seek(position)?,
        };
        self.accept_seek_outcome(target, outcome)
    }

    fn start_source_replacement(
        &self,
        command: &SourceCommand,
    ) -> (mpsc::Receiver<Replacement>, ReaderControl) {
        let target = command.target();
        let (info, base_offset, cause) = match command {
            SourceCommand::Seek(_) => (
                self.decode.active().media_info().cloned(),
                self.decode.active().base_offset(),
                RecreateCause::VariantSwitch,
            ),
            SourceCommand::Rate { .. } => (
                self.decode.active().media_info().cloned(),
                self.decode.active().base_offset(),
                RecreateCause::HostRateChange,
            ),
            SourceCommand::Recreate { recreate, .. } => {
                (recreate.media_info.clone(), recreate.offset, recreate.cause)
            }
        };
        let shared = self.shared_stream.clone();
        let control = shared.new_reader_control();
        control.set_worker_wake(self.wake.clone());
        let worker_control = control.clone();
        let factory = self.factory.clone();
        let host_rate = self.host_rate;
        let gapless_mode = self.decode.gapless_mode();
        let require_current_media = matches!(
            command,
            SourceCommand::Recreate {
                recreate: RecreateState {
                    media_info: None,
                    cause: RecreateCause::VariantSwitch,
                    ..
                },
                ..
            }
        );
        let wake = self.wake.clone();
        let (completed, completion) = mpsc::channel();
        platform::spawn_rebuild(&self.runtime, move || {
            let result = (|| {
                if worker_control.is_cancelled() {
                    return Err(DecodeError::Interrupted);
                }
                if let Some(target) = target {
                    shared
                        .seek_time_anchor(DecodeResult::from(target)?)
                        .map_err(|source| DecodeError::Io { source })?;
                }
                if worker_control.is_cancelled() {
                    return Err(DecodeError::Interrupted);
                }
                let offset = if matches!(cause, RecreateCause::VariantSwitch)
                    && shared.variant_control().is_some()
                {
                    shared
                        .format_change_segment_range()
                        .map_err(DecodeError::backend)?
                        .start
                } else {
                    base_offset
                };
                shared
                    .probe_seek(SeekFrom::Start(offset))
                    .map_err(|source| DecodeError::Io { source })?;
                let reader = shared
                    .open_rebuild_reader_with_control(offset, worker_control.clone())
                    .map_err(|source| DecodeError::Io { source })?;
                let info = info.or_else(|| shared.media_info());
                if require_current_media && info.is_none() {
                    return Err(DecodeError::InvalidData {
                        detail: "retired reader has no current media information",
                    });
                }
                factory
                    .build_generation(reader, info, offset, target, host_rate, gapless_mode)
                    .map(|(generation, outcome)| (generation, outcome, cause))
            })();
            drop(completed.send(result));
            wake.wake();
        });
        (completion, control)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_platform::{
        thread::{self, ThreadClass},
        tokio::runtime::Handle,
    };

    pub(super) fn spawn_rebuild(runtime: &Handle, job: impl FnOnce() + Send + 'static) {
        let runtime = runtime.clone();
        drop(thread::spawn_named("kithara-audio-rebuild", move || {
            drop(thread::set_current_class(ThreadClass::AudioFeed));
            let _guard = runtime.enter();
            job();
        }));
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_platform::tokio::{runtime::Handle, task::spawn_blocking_on};

    pub(super) fn spawn_rebuild(runtime: &Handle, job: impl FnOnce() + Send + 'static) {
        drop(spawn_blocking_on(runtime, job));
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_decode::{DecodeError, GaplessMode, InputState};
    use kithara_platform::sync::{Arc, Mutex, mpsc};
    use kithara_signal::{AudioSpec, ChannelLayout};
    use kithara_stream::ReaderControl;
    use kithara_test_utils::kithara;

    use super::{ChangeWork, InFlight, Replacement, SourceChange, SourceCommand};
    use crate::pipeline::{
        decode::DecoderGeneration,
        rebuild::RecreateCause,
        source::{
            core::OwnerPhase,
            tests::rebuild::{
                RebuildFixture, TestDecoder, media_info, recreate_state, test_source,
            },
        },
    };

    /// One real completion channel plus its cancellation control, as a build
    /// worker would hand back. The sender stays alive so `try_recv` observes
    /// `Empty`; dropping the sender observes a disconnect.
    fn channel() -> (
        mpsc::Sender<Replacement>,
        mpsc::Receiver<Replacement>,
        ReaderControl,
    ) {
        let (completed, completion) = mpsc::channel();
        let control = ReaderControl::new(None);
        (completed, completion, control)
    }

    fn building(completion: mpsc::Receiver<Replacement>, control: ReaderControl) -> ChangeWork {
        ChangeWork::Building(InFlight {
            completion,
            control,
        })
    }

    fn retiring(completion: mpsc::Receiver<Replacement>, control: ReaderControl) -> ChangeWork {
        ChangeWork::Retiring(InFlight {
            completion,
            control,
        })
    }

    fn recreate() -> SourceCommand {
        SourceCommand::Recreate {
            recreate: recreate_state(1),
            landing: None,
            apply_seek: false,
        }
    }

    fn generation(id: u64, drops: Arc<Mutex<Vec<u64>>>) -> DecoderGeneration {
        DecoderGeneration::new(
            Box::new(TestDecoder::new(id, drops)),
            Some(media_info(1)),
            0,
            None,
            None,
            GaplessMode::Disabled,
        )
    }

    /// Swap the active decoder for one whose input is busy, so a following
    /// `ReleasingReplacement` step parks instead of spawning a real worker.
    async fn busy_source() -> RebuildFixture {
        let mut fixture = test_source(1).await;
        let input_state = Arc::new(Mutex::new(InputState::Busy));
        let mut decoder = TestDecoder::new(2, fixture.drops.clone());
        decoder.input_state = input_state;
        drop(fixture.source.decode.replace_active(DecoderGeneration::new(
            Box::new(decoder),
            Some(media_info(1)),
            0,
            None,
            None,
            GaplessMode::Disabled,
        )));
        fixture
    }

    #[kithara::test(tokio)]
    async fn building_polls_empty_channel_without_advancing() {
        let mut fixture = test_source(1).await;
        let (_completed, completion, control) = channel();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: building(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Ok(None)));
        assert!(matches!(
            fixture.source.phase,
            OwnerPhase::Changing(SourceChange {
                work: ChangeWork::Building(_),
                ..
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn retiring_polls_empty_channel_without_advancing() {
        let mut fixture = test_source(1).await;
        let (_completed, completion, control) = channel();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: retiring(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Ok(None)));
        assert!(matches!(
            fixture.source.phase,
            OwnerPhase::Changing(SourceChange {
                work: ChangeWork::Retiring(_),
                ..
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn building_reports_construction_channel_closed() {
        let mut fixture = test_source(1).await;
        let (completed, completion, control) = channel();
        drop(completed);
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: building(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(
            result,
            Err(DecodeError::InvalidData {
                detail: "source construction channel closed"
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn retiring_reports_retiring_channel_closed() {
        let mut fixture = test_source(1).await;
        let (completed, completion, control) = channel();
        drop(completed);
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: retiring(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(
            result,
            Err(DecodeError::InvalidData {
                detail: "retiring source construction channel closed"
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn retiring_ignores_worker_error_and_retries_release() {
        let mut fixture = busy_source().await;
        let (completed, completion, control) = channel();
        completed.send(Err(DecodeError::Interrupted)).unwrap();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: retiring(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Ok(None)));
        assert!(matches!(
            fixture.source.phase,
            OwnerPhase::Changing(SourceChange {
                work: ChangeWork::ReleasingReplacement,
                ..
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn supersession_cancels_same_control_and_keeps_receiver() {
        let mut fixture = busy_source().await;
        let (completed, completion, control) = channel();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: building(completion, control.clone()),
        });

        let first = fixture.source.request_source_change(recreate());
        assert!(matches!(first, Ok(None)));
        assert!(control.is_cancelled());

        let second = fixture.source.request_source_change(recreate());
        assert!(matches!(second, Ok(None)));
        assert!(control.is_cancelled());

        completed.send(Err(DecodeError::Interrupted)).unwrap();
        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Ok(None)));
        assert!(matches!(
            fixture.source.phase,
            OwnerPhase::Changing(SourceChange {
                work: ChangeWork::ReleasingReplacement,
                ..
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn stale_superseded_generation_is_dropped_before_next_build() {
        let mut fixture = busy_source().await;
        let (completed, completion, control) = channel();
        let stale = generation(42, fixture.drops.clone());
        completed
            .send(Ok((stale, None, RecreateCause::VariantSwitch)))
            .unwrap();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: retiring(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Ok(None)));
        assert!(fixture.drops.lock().contains(&42));
        assert!(matches!(
            fixture.source.phase,
            OwnerPhase::Changing(SourceChange {
                work: ChangeWork::ReleasingReplacement,
                ..
            })
        ));
    }

    #[kithara::test(tokio)]
    async fn cancelled_building_drops_result_without_publishing() {
        let mut fixture = test_source(1).await;
        let (completed, completion, control) = channel();
        let built = generation(42, fixture.drops.clone());
        completed
            .send(Ok((built, None, RecreateCause::VariantSwitch)))
            .unwrap();
        control.cancel();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: building(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(matches!(result, Err(DecodeError::Interrupted)));
        assert!(fixture.drops.lock().contains(&42));
        assert!(!fixture.drops.lock().contains(&1));
    }

    #[kithara::test(tokio)]
    async fn profile_failure_leaves_active_decoder_in_place() {
        let mut fixture = test_source(1).await;
        let (completed, completion, control) = channel();
        let mut built = TestDecoder::new(42, fixture.drops.clone());
        built.output_spec = AudioSpec::new(ChannelLayout::unspecified(u16::MAX), NonZeroU32::MAX);
        let built = DecoderGeneration::new(
            Box::new(built),
            Some(media_info(1)),
            0,
            None,
            None,
            GaplessMode::Disabled,
        );
        completed
            .send(Ok((built, None, RecreateCause::VariantSwitch)))
            .unwrap();
        fixture.source.phase = OwnerPhase::Changing(SourceChange {
            command: recreate(),
            work: building(completion, control),
        });

        let result = fixture.source.drive_source_change();

        assert!(result.is_err());
        assert!(fixture.drops.lock().contains(&42));
        assert!(!fixture.drops.lock().contains(&1));
    }
}
