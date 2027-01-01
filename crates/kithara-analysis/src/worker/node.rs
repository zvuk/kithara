use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::HasPool;
use kithara_platform::{
    CancelToken,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
};
use kithara_resampler::ResamplerBackend;
use kithara_worker::{ComputeSubmitError, Task, TaskContext, TickResult};
use tracing::{debug, warn};

pub(crate) use super::task::Job;
use super::{AnalysisError, AnalysisTask};
use crate::{
    analyzer::{AnalyzerBuilder, Detector},
    slots::beat::{DetectOutput, DetectRequest, detect},
};

struct DetectJob {
    pass_cancel: CancelToken,
    request: DetectRequest,
}

struct DetectDone {
    output: Option<DetectOutput>,
}

enum DetectorState {
    Disabled,
    Idle,
    Retry(DetectJob),
    Running,
    Unavailable,
}

pub(crate) struct AnalysisNode<B, S>
where
    B: ResamplerBackend,
{
    builder: AnalyzerBuilder<B, S>,
    detector_state: DetectorState,
    chunk_seconds: NonZeroU32,
    publish_seconds: NonZeroU32,
    producer_drain_limit: NonZeroUsize,
    _completion: Option<Sender<()>>,
    current: Option<AnalysisTask<B, S>>,
    detector: Option<Detector>,
    completed: Receiver<DetectDone>,
    jobs: Receiver<Job>,
    completion: Sender<DetectDone>,
    context: TaskContext,
}

impl<B, S> AnalysisNode<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    #[cfg(test)]
    pub(crate) fn new(
        builder: AnalyzerBuilder<B, S>,
        jobs: Receiver<Job>,
        context: TaskContext,
        chunk_seconds: NonZeroU32,
        producer_drain_limit: NonZeroUsize,
        publish_seconds: NonZeroU32,
    ) -> Self {
        Self::with_completion(
            builder,
            jobs,
            context,
            chunk_seconds,
            producer_drain_limit,
            publish_seconds,
            None,
        )
    }

    fn accept_completion(&mut self) -> bool {
        let Ok(done) = self.completed.try_recv() else {
            return false;
        };
        self.detector_state = DetectorState::Idle;
        let Some(current) = &mut self.current else {
            return true;
        };
        if !current.cancel_token().is_cancelled()
            && let Some(output) = done.output
        {
            current.apply_detection(output);
        }
        true
    }

    fn accept_job(&mut self) -> TickResult {
        match self.jobs.try_recv() {
            Ok(mut job) => {
                let report = job.report.take();
                let mut task = match AnalysisTask::new(
                    job,
                    &self.builder,
                    self.chunk_seconds,
                    self.producer_drain_limit,
                    self.publish_seconds,
                ) {
                    Ok(task) => task,
                    Err(error) => {
                        warn!(?error, "analysis: resume checkpoint rejected");
                        if let Some(report) = report {
                            report.send(Err(AnalysisError::Resume(error))).ok();
                        }
                        return TickResult::Progress;
                    }
                };
                task.report = report;
                self.current = Some(task);
                self.tick_current()
            }
            Err(TryRecvError::Disconnected) => TickResult::Done,
            Err(_) => TickResult::UpstreamPending,
        }
    }

    fn clear_finished(&mut self) {
        if !self.current.as_ref().is_some_and(AnalysisTask::is_done) {
            return;
        }
        self.current = None;
        let state = std::mem::replace(&mut self.detector_state, DetectorState::Disabled);
        self.detector_state = match state {
            DetectorState::Retry(_) => DetectorState::Idle,
            state => state,
        };
    }

    fn drive_detection(&mut self) -> Option<TickResult> {
        let state = std::mem::replace(&mut self.detector_state, DetectorState::Disabled);
        match state {
            DetectorState::Disabled => {
                self.detector_state = DetectorState::Disabled;
                None
            }
            DetectorState::Unavailable => {
                self.detector_state = DetectorState::Unavailable;
                let current = self.current.as_mut()?;
                if current.prepare_detection().is_some() {
                    current.fail_compute_unavailable();
                    Some(TickResult::Progress)
                } else {
                    None
                }
            }
            DetectorState::Running => {
                self.detector_state = DetectorState::Running;
                self.current
                    .as_ref()
                    .is_some_and(AnalysisTask::is_ending)
                    .then_some(TickResult::Backpressured)
            }
            DetectorState::Retry(job) => {
                let live = self.current.is_some() && !job.pass_cancel.is_cancelled();
                if live {
                    Some(self.submit_detection(job))
                } else {
                    self.detector_state = DetectorState::Idle;
                    None
                }
            }
            DetectorState::Idle => {
                let Some(current) = &mut self.current else {
                    self.detector_state = DetectorState::Idle;
                    return None;
                };
                if current.cancel_token().is_cancelled() {
                    self.detector_state = DetectorState::Idle;
                    return None;
                }
                let Some(request) = current.prepare_detection() else {
                    self.detector_state = DetectorState::Idle;
                    return None;
                };
                let pass_cancel = current.cancel_token().clone();
                Some(self.submit_detection(DetectJob {
                    pass_cancel,
                    request,
                }))
            }
        }
    }

    fn submit_detection(&mut self, job: DetectJob) -> TickResult {
        let completion = self.completion.clone();
        let Some(detector) = self.detector.clone() else {
            self.detector_state = DetectorState::Disabled;
            return TickResult::Progress;
        };
        match self.context.submit_compute(job, move |compute, job| {
            let cancel = compute.cancel_group().clone() | job.pass_cancel.clone();
            let output = if cancel.is_cancelled() {
                None
            } else {
                debug!("analysis: beat compute started");
                let output = detect(job.request, &detector);
                debug!("analysis: beat compute finished");
                (!cancel.is_cancelled()).then_some(output)
            };
            completion.send(DetectDone { output }).ok();
        }) {
            Ok(()) => {
                debug!("analysis: beat compute submitted");
                self.detector_state = DetectorState::Running;
                TickResult::Progress
            }
            Err(rejected) if rejected.reason() == ComputeSubmitError::Saturated => {
                self.detector_state = DetectorState::Retry(rejected.recover_payload());
                TickResult::Backpressured
            }
            Err(rejected) => {
                let reason = rejected.reason();
                drop(rejected.recover_payload());
                self.detector_state = DetectorState::Unavailable;
                if let Some(current) = &mut self.current {
                    current.fail_compute_unavailable();
                }
                debug_assert!(matches!(
                    reason,
                    ComputeSubmitError::Cancelled | ComputeSubmitError::Unavailable
                ));
                TickResult::Progress
            }
        }
    }

    fn tick_current(&mut self) -> TickResult {
        let ending = self.current.as_ref().is_some_and(AnalysisTask::is_ending);
        let cancelled = self
            .current
            .as_ref()
            .is_some_and(|current| current.cancel_token().is_cancelled());
        if ending
            && !cancelled
            && let Some(result) = self.drive_detection()
        {
            return result;
        }

        let Some(current) = &mut self.current else {
            return TickResult::UpstreamPending;
        };
        let result = current.tick(&self.builder, None);
        self.clear_finished();
        if self.current.is_none() {
            return TickResult::Progress;
        }
        match self.drive_detection() {
            Some(TickResult::Progress) => TickResult::Progress,
            Some(waiting) if result != TickResult::Progress => waiting,
            _ => result,
        }
    }

    pub(crate) fn with_completion(
        mut builder: AnalyzerBuilder<B, S>,
        jobs: Receiver<Job>,
        context: TaskContext,
        chunk_seconds: NonZeroU32,
        producer_drain_limit: NonZeroUsize,
        publish_seconds: NonZeroU32,
        task_completion: Option<Sender<()>>,
    ) -> Self {
        let detector = match builder.take_detector() {
            Ok(detector) => detector,
            Err(error) => {
                warn!(
                    ?error,
                    "analysis: beat detector is unavailable for this pass"
                );
                None
            }
        };
        let detector_state = if detector.is_some() {
            DetectorState::Idle
        } else {
            DetectorState::Disabled
        };
        let (completion, completed) = mpsc::channel();
        Self {
            builder,
            chunk_seconds,
            completed,
            completion,
            context,
            detector,
            detector_state,
            jobs,
            producer_drain_limit,
            publish_seconds,
            _completion: task_completion,
            current: None,
        }
    }
}

impl<B, S> Task for AnalysisNode<B, S>
where
    B: ResamplerBackend,
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn on_cancel(&mut self) {
        self.current = None;
    }

    fn tick(&mut self) -> TickResult {
        let completed = self.accept_completion();
        let result = if self.current.is_some() {
            self.tick_current()
        } else {
            self.accept_job()
        };
        if completed && result != TickResult::Done {
            TickResult::Progress
        } else {
            result
        }
    }
}
