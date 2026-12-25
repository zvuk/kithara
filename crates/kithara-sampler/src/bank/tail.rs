use std::{fmt, future::Future};

use kithara_audio::{Audio, AudioConfig, NoResamplerBackend};
use kithara_bufpool::HasPool;
use kithara_command::{
    Batch, ChannelConfig, Inbox, Outcome, Rejection, SendError, Sender, Seq, When, channel,
};
use kithara_events::EventBus;
use kithara_platform::time::Duration;
use kithara_render::{
    DecoderNode, Dispatched, DispatcherCommand, DispatcherProtocol, LaneId, LaneProtocol,
    LaneStart, LoadRefusal, LoadRequest, Open, OpenResult, OpenedPcm, PcmPacket, PcmReceiver,
    PlayWorker, ServiceClass, TrackConfig,
};
use kithara_stream::{Stream, StreamType};
use kithara_worker::TaskHandle;

use crate::consts;

/// Prepared off-RT streaming tail backed by [`PcmReceiver`] for one DFD voice.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct DfdTail {
    pub(crate) receiver: Box<PcmReceiver>,
    #[field(get, copy)]
    pub(crate) start_frame: usize,
    #[field(get, copy)]
    pub(crate) lane: Option<LaneId>,
}

impl DfdTail {
    /// Wraps an opened [`PcmReceiver`] whose stream begins at `start_frame` in slice coordinates.
    #[must_use]
    pub fn new(mut receiver: PcmReceiver, start_frame: usize) -> Self {
        receiver.set_playing(true);
        Self {
            receiver: Box::new(receiver),
            start_frame,
            lane: None,
        }
    }
}

/// Completed off-RT tail open from [`DfdDispatcher::poll`].
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct LoadedTail {
    #[field(get, copy)]
    seq: Seq,
    #[field(get, copy)]
    lane: LaneId,
    pub(crate) tail: Option<DfdTail>,
}

impl LoadedTail {
    /// Extracts the prepared [`DfdTail`] to attach to a voice command.
    pub fn take_tail(&mut self) -> Option<DfdTail> {
        self.tail.take()
    }
}

/// Source open request dispatched onto [`PlayWorker`] for a DFD tail.
#[non_exhaustive]
pub struct DfdOpen<S, T: StreamType> {
    worker: PlayWorker<S>,
    audio: AudioConfig<T, NoResamplerBackend>,
    track: TrackConfig,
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
    type Opened = OpenedPcm;

    fn open(
        self,
        position: Duration,
        start: LaneStart,
        inbox: Inbox<LaneProtocol>,
    ) -> impl Future<Output = OpenResult<Self::Opened, Self::Lane>> {
        self.worker
            .load(self.audio, self.track, position, start, inbox)
    }
}

/// Off-RT coordinator opening and retiring [`PcmReceiver`] tails on a [`PlayWorker`].
#[non_exhaustive]
pub struct DfdDispatcher<S, T: StreamType> {
    worker: PlayWorker<S>,
    sender: Sender<DispatcherProtocol<DfdOpen<S, T>>>,
    _task: TaskHandle,
    pending: Vec<(Seq, usize)>,
}

impl<S, T> DfdDispatcher<S, T>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    T: StreamType<Events = EventBus> + Send + 'static,
    T::Config: Send,
{
    /// Registers a DFD tail dispatcher on `worker`.
    ///
    /// # Errors
    /// Returns [`LoadRefusal`] if `worker` already runs a dispatcher or stopped.
    pub fn try_new(worker: PlayWorker<S>) -> Result<Self, LoadRefusal> {
        let (sender, inbox) = channel(ChannelConfig::builder().capacity(consts::COMMANDS).build());
        Ok(Self {
            _task: worker.start_dispatcher(inbox)?,
            worker,
            sender,
            pending: Vec::new(),
        })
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
    ) -> Result<Seq, SendError<DispatcherProtocol<DfdOpen<S, T>>>> {
        let cmd = DispatcherCommand::Load(Box::new(LoadRequest {
            item: DfdOpen {
                worker: self.worker.clone(),
                audio,
                track,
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
        self.pending.push((seq, start_frame));
        self.worker.wake();
        Ok(seq)
    }

    /// Drains ready tail opens or load refusals from [`PlayWorker`].
    pub fn poll(
        &mut self,
    ) -> impl Iterator<Item = Result<LoadedTail, (Seq, Rejection<LoadRefusal>)>> + '_ {
        let pending = &mut self.pending;
        self.sender.receipts().filter_map(move |receipt| {
            let seq = receipt.seq();
            let start_frame = pending
                .iter()
                .position(|(id, _)| *id == seq)
                .map_or(0, |idx| pending.swap_remove(idx).1);
            let (outcome, _): (
                Outcome<DispatcherProtocol<DfdOpen<S, T>>>,
                Batch<DispatcherProtocol<DfdOpen<S, T>>>,
            ) = receipt.into();
            match outcome {
                Outcome::Applied {
                    data: Dispatched::Loaded(loaded),
                    ..
                } => {
                    let mut tail = DfdTail::new(loaded.opened.receiver, start_frame);
                    tail.lane = Some(loaded.lane);
                    Some(Ok(LoadedTail {
                        seq,
                        lane: loaded.lane,
                        tail: Some(tail),
                    }))
                }
                Outcome::Applied { .. } => None,
                Outcome::Rejected(rejection) => Some(Err((seq, rejection))),
            }
        })
    }

    /// Releases a retired worker lane off-RT.
    pub fn release(&mut self, lane: LaneId) {
        let batch = Batch {
            basis: Vec::new(),
            commands: vec![DispatcherCommand::Release(lane)],
        };
        if self.sender.send(When::Next, batch).is_ok() {
            self.worker.wake();
        }
    }
}

pub(crate) struct RetiredDfd {
    pub(crate) receiver: Box<PcmReceiver>,
    pub(crate) packet: Option<PcmPacket>,
    pub(crate) overflow: Option<PcmPacket>,
    pub(crate) lane: Option<LaneId>,
}
