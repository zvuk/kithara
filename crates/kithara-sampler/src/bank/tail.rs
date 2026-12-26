use std::fmt;

use kithara_audio::{Audio, AudioConfig, NoResamplerBackend};
use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, Rejection, SendError, Sender, Seq, When, channel,
};
use kithara_events::EventBus;
use kithara_platform::time::Duration;
use kithara_render::{
    DecoderNode, Dispatched, DispatcherCommand, DispatcherProtocol, LaneId, LaneProtocol,
    LaneStart, LoadRefusal, LoadRequest, Loaded, Open, OpenResult, PcmReceiver, PlayWorker,
    ServiceClass, TrackConfig,
};
use kithara_stream::{Stream, StreamType};
use kithara_worker::TaskHandle;

use crate::{DfdSlice, consts};

type DfdProtocol<S, T> = DispatcherProtocol<DfdOpen<S, T>>;
type DfdReceipt<S, T> = (Outcome<DfdProtocol<S, T>>, Batch<DfdProtocol<S, T>>);
type DfdResult = Result<(Seq, Loaded<DfdTail>), (Seq, Rejection<LoadRefusal>)>;

/// Prepared off-RT streaming tail backed by [`PcmReceiver`] for one DFD voice.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct DfdTail {
    pub(crate) receiver: Box<PcmReceiver>,
    #[field(get, copy)]
    pub(crate) lane: Option<LaneId>,
    #[field(get, copy)]
    pub(crate) start_frame: usize,
}

impl DfdTail {
    /// Wraps an opened [`PcmReceiver`] whose stream begins at `start_frame` in slice coordinates.
    #[must_use]
    pub fn new(mut receiver: PcmReceiver, start_frame: usize) -> Self {
        receiver.set_playing(true);
        Self {
            start_frame,
            receiver: Box::new(receiver),
            lane: None,
        }
    }

    pub(crate) fn covers(&self, dfd: &DfdSlice) -> bool {
        let spec = dfd.attack_head().pcm().spec();
        let end = dfd.source_start() + dfd.head_frames();
        self.receiver.spec() == spec
            && self.start_frame <= dfd.head_frames()
            && self.receiver.next_chunk_info().is_none_or(|info| {
                info.spec == spec && usize::try_from(info.frame_offset).is_ok_and(|at| at <= end)
            })
    }
}

/// Source open request dispatched onto [`PlayWorker`] for a DFD tail.
#[non_exhaustive]
pub struct DfdOpen<S, T: StreamType> {
    audio: AudioConfig<T, NoResamplerBackend>,
    worker: PlayWorker<S>,
    track: TrackConfig,
    start_frame: usize,
}

impl<S, T: StreamType> fmt::Debug for DfdOpen<S, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DfdOpen").finish_non_exhaustive()
    }
}

impl<S, T> Open for DfdOpen<S, T>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    T: StreamType<Events = EventBus>,
{
    type Lane = DecoderNode<Audio<Stream<T>>, S>;
    type Opened = DfdTail;

    async fn open(
        self,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> OpenResult<Self::Opened, Self::Lane> {
        let (opened, lane, latency) = self
            .worker
            .load(self.audio, self.track, position, start, inbox)
            .await?;
        Ok((
            DfdTail::new(opened.receiver, self.start_frame),
            lane,
            latency,
        ))
    }
}

/// Off-RT coordinator opening and retiring [`PcmReceiver`] tails on a [`PlayWorker`].
#[non_exhaustive]
pub struct DfdDispatcher<S, T: StreamType>
where
    DfdOpen<S, T>: Open,
{
    worker: PlayWorker<S>,
    sender: Sender<DfdProtocol<S, T>>,
    _task: TaskHandle,
}

impl<S, T> DfdDispatcher<S, T>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    T: StreamType<Events = EventBus> + Send + 'static,
    T::Config: Send,
{
    /// Drains ready tail opens or load refusals from [`PlayWorker`].
    pub fn poll(&mut self) -> impl Iterator<Item = DfdResult> + '_ {
        self.sender.receipts().filter_map(move |receipt| {
            let seq = receipt.seq();
            let (outcome, _): DfdReceipt<S, T> = receipt.into();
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

    /// Requests a streaming tail starting at `position` (`start_frame` in slice coordinates).
    ///
    /// # Errors
    /// Returns [`SendError`] if the dispatcher command ring is full or closed.
    pub fn request(
        &mut self,
        audio: AudioConfig<T, NoResamplerBackend>,
        track: TrackConfig,
        position: Duration,
        start_frame: usize,
    ) -> Result<Seq, SendError<DfdProtocol<S, T>>> {
        let cmd = DispatcherCommand::Load(Box::new(LoadRequest {
            position,
            item: DfdOpen {
                audio,
                track,
                start_frame,
                worker: self.worker.clone(),
            },
            class: ServiceClass::Warm,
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
