use std::{
    fmt,
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use kithara_audio::{AudioConfig, NoResamplerBackend};
use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, Rejection, SendError, Sender, Seq, When, channel,
};
use kithara_events::EventBus;
use kithara_platform::{sync::mpsc, time::Duration};
use kithara_render::{
    Dispatched, DispatcherCommand, DispatcherProtocol, LaneId, LaneProtocol, LaneStart, LaneTask,
    LoadRefusal, LoadRequest, Loaded, Open, OpenResult, PcmReceiver, PlayWorker, ServiceClass,
    TrackConfig,
};
use kithara_signal::SignalError;
use kithara_stream::StreamType;
use kithara_worker::{Priority, Task, TaskHandle, TickResult};

use crate::{DfdSlice, consts};

type DfdProtocol = DispatcherProtocol<DfdOpen>;
type DfdReceipt = (Outcome<DfdProtocol>, Batch<DfdProtocol>);
type DfdResult = Result<(Seq, Loaded<DfdTail>), (Seq, Rejection<LoadRefusal>)>;
type OpenFuture = Pin<Box<dyn Future<Output = OpenResult<DfdTail, DfdLane>>>>;

/// Why [`DfdDispatcher::request`] did not admit a tail open.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DfdRequestError {
    /// The tail start frame has no representable source duration.
    #[error(transparent)]
    Position(#[from] SignalError),
    /// The dispatcher command ring is full or closed.
    #[error(transparent)]
    Send(#[from] SendError<DfdProtocol>),
}

/// Prepared off-RT streaming tail backed by [`PcmReceiver`] for one DFD voice.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct DfdTail {
    pub(crate) receiver: Box<PcmReceiver>,
    #[field(get, copy)]
    pub(crate) lane: Option<LaneId>,
    pub(crate) on_abandon: Option<mpsc::Sender<LaneId>>,
}

impl fmt::Debug for DfdTail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DfdTail")
            .field("lane", &self.lane)
            .finish_non_exhaustive()
    }
}

impl Drop for DfdTail {
    fn drop(&mut self) {
        if let (Some(sender), Some(lane)) = (&self.on_abandon, self.lane) {
            sender.send(lane).ok();
        }
    }
}

impl DfdTail {
    /// Wraps an opened [`PcmReceiver`] and marks it playing.
    #[must_use]
    pub fn new(mut receiver: PcmReceiver) -> Self {
        receiver.set_playing(true);
        Self {
            receiver: Box::new(receiver),
            lane: None,
            on_abandon: None,
        }
    }

    pub(crate) fn covers(&self, dfd: &DfdSlice) -> bool {
        let spec = dfd.spec();
        let end = dfd.source_start() + dfd.head_frames();
        self.receiver.spec() == spec
            && self.receiver.next_chunk_info().is_none_or(|info| {
                info.spec == spec && usize::try_from(info.frame_offset).is_ok_and(|at| at <= end)
            })
    }
}

/// Worker lane that erases the concrete [`StreamType`] decoder.
pub struct DfdLane(Box<dyn LaneTask>);

impl Task for DfdLane {
    delegate::delegate! {
        to self.0 {
            fn backpressure_recheck(&self) -> Option<Duration>;
            fn on_cancel(&mut self);
            fn priority(&self) -> Option<Priority>;
            fn recycle(&mut self);
            fn tick(&mut self) -> TickResult;
            fn warm_up(&mut self);
        }
    }
}

impl LaneTask for DfdLane {
    delegate::delegate! {
        to self.0 {
            fn poll_commands(&mut self, cx: &mut Context<'_>) -> Poll<()>;
            fn preload_status(&mut self) -> Result<bool, LoadRefusal>;
            fn set_priority(&mut self, class: ServiceClass);
        }
    }
}

trait ErasedOpen: fmt::Debug + Send {
    fn open(
        self: Box<Self>,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> OpenFuture;
}

struct TypedOpen<S, T: StreamType> {
    audio: AudioConfig<T, NoResamplerBackend>,
    worker: PlayWorker<S>,
    track: TrackConfig,
}

impl<S, T: StreamType> fmt::Debug for TypedOpen<S, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedOpen").finish_non_exhaustive()
    }
}

impl<S, T> ErasedOpen for TypedOpen<S, T>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    T: StreamType<Events = EventBus> + Send + 'static,
    T::Config: Send,
{
    fn open(
        self: Box<Self>,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> OpenFuture {
        Box::pin(async move {
            let (opened, lane, latency) = self
                .worker
                .load(self.audio, self.track, position, start, inbox)
                .await?;
            Ok((
                DfdTail::new(opened.receiver),
                DfdLane(Box::new(lane)),
                latency,
            ))
        })
    }
}

/// Source open request dispatched onto [`PlayWorker`] for a DFD tail.
#[non_exhaustive]
pub struct DfdOpen {
    item: Box<dyn ErasedOpen>,
}

impl fmt::Debug for DfdOpen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DfdOpen").finish_non_exhaustive()
    }
}

impl Open for DfdOpen {
    type Lane = DfdLane;
    type Opened = DfdTail;

    async fn open(
        self,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> OpenResult<Self::Opened, Self::Lane> {
        self.item.open(position, start, inbox).await
    }
}

/// Off-RT coordinator opening and retiring [`PcmReceiver`] tails on one [`PlayWorker`].
#[non_exhaustive]
pub struct DfdDispatcher<S> {
    worker: PlayWorker<S>,
    sender: Sender<DfdProtocol>,
    _task: TaskHandle,
}

impl<S> DfdDispatcher<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Drains ready tail opens or load refusals from [`PlayWorker`].
    pub fn poll(&mut self) -> impl Iterator<Item = DfdResult> + '_ {
        self.sender.receipts().filter_map(move |receipt| {
            let seq = receipt.seq();
            let (outcome, _): DfdReceipt = receipt.into();
            match outcome {
                Outcome::Applied {
                    data: Dispatched::Loaded(mut loaded),
                    ..
                } => {
                    loaded.opened.lane = Some(loaded.lane);
                    Some(Ok((seq, loaded)))
                }
                Outcome::Applied { .. } => None,
                Outcome::Rejected(rejection) => Some(Err((seq, rejection))),
            }
        })
    }

    /// Releases a retired worker lane off-RT.
    ///
    /// # Errors
    /// Returns the lane for retry if the dispatcher is full or closed.
    pub fn release(&mut self, lane: LaneId) -> Result<(), LaneId> {
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![DispatcherCommand::Release(lane)],
        };
        self.sender.send(When::Next, batch).map_err(|_| lane)?;
        self.worker.wake();
        Ok(())
    }

    /// Requests a streaming tail for `slice` after its resident attack head.
    ///
    /// # Errors
    /// Returns [`DfdRequestError`] on position overflow or a full or closed command ring.
    pub fn request<T>(
        &mut self,
        audio: AudioConfig<T, NoResamplerBackend>,
        track: TrackConfig,
        slice: &DfdSlice,
    ) -> Result<Seq, DfdRequestError>
    where
        T: StreamType<Events = EventBus> + Send + 'static,
        T::Config: Send,
    {
        let position = tail_position(slice)?;
        let cmd = DispatcherCommand::Load(Box::new(LoadRequest {
            item: DfdOpen {
                item: Box::new(TypedOpen {
                    audio,
                    track,
                    worker: self.worker.clone(),
                }),
            },
            class: ServiceClass::Warm,
            position,
            start: LaneStart::default(),
            inbox: self.worker.lane_channel().1,
        }));
        let seq = self.sender.send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![cmd],
            },
        )?;
        self.worker.wake();
        Ok(seq)
    }

    /// Registers a DFD tail dispatcher on `worker`.
    ///
    /// # Errors
    /// Returns [`LoadRefusal`] if `worker` already runs a dispatcher or stopped.
    pub fn try_new(worker: PlayWorker<S>) -> Result<Self, LoadRefusal> {
        let (sender, inbox) = channel(ChannelConfig::builder().capacity(consts::COMMANDS).build());
        let task = worker.start_dispatcher(inbox)?;
        Ok(Self {
            worker,
            sender,
            _task: task,
        })
    }
}

pub(super) fn tail_position(slice: &DfdSlice) -> Result<Duration, SignalError> {
    let spec = slice.spec();
    let frames = slice
        .source_start()
        .checked_add(slice.head_frames())
        .and_then(|frames| u64::try_from(frames).ok())
        .ok_or_else(|| SignalError::DurationOverflow {
            frames: u64::MAX,
            sample_rate: spec.sample_rate.get(),
        })?;
    let raw = spec.duration_for(frames)?;
    Ok(raw.saturating_sub(slice.media_origin()))
}
