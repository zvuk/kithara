use std::{marker::PhantomData, num::NonZeroU32};

use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_command::{Live, ScopedConfig, mailbox};
use kithara_config::Config;
use kithara_platform::{
    maybe_send::MaybeSend,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
        mpsc::TryRecvError,
    },
    time::Duration,
};
use kithara_play::PlayError;
use kithara_test_utils::kithara;
use kithara_worker::{Dispatcher, Task, TaskConfig, TickResult};
use thiserror::Error;

use super::{
    OfflineSessionClient, OfflineTaskHandle, OfflineTaskRoute,
    backend::{BackendConfig, OfflineStream},
};
use crate::{
    HostCore, HostOwner, HostSettings,
    rt::SessionOutput,
    session::{
        context::SessionGraph,
        decks::{DeckInbox, DeckMsg},
        dispatch::OwnerPosts,
        protocol::HostMailbox,
        queue::HostProtocol,
        state::{HostRoot, RootView, SessionBufferConfig, SessionState, SessionStream},
    },
};

pub(crate) mod consts {
    pub(crate) const CHANNELS: usize = 2;
}

pub(in crate::session::offline) enum OfflineMsg {
    Posted,
    Deck(DeckMsg),
    Render(RenderRequest),
    Shutdown(mpsc::Sender<()>),
}

pub(in crate::session::offline) struct RenderRequest {
    pub(super) position: u64,
    pub(super) frames: u32,
    pub(super) answer: mpsc::Sender<Result<SampleBuffer, OfflineSessionError>>,
}

struct OfflineSessionTask<S, O: HostOwner<S>> {
    cmd_rx: mpsc::Receiver<OfflineMsg>,
    mailbox: HostMailbox<O::Command>,
    owner: O,
    /// The sole cursor value, published through weak read views.
    position: Arc<AtomicU64>,
    /// Dropped after the owner and cursor publisher, acknowledging their closure.
    shutdown_completion: Option<mpsc::Sender<()>>,
    posts: OwnerPosts,
    max_block_frames: NonZeroU32,
    pools: PoolRegion<S>,
    marker: PhantomData<fn() -> S>,
}

#[derive(Config)]
#[config(construction)]
pub(crate) struct OfflineTaskConfig<S> {
    #[config(skip = "applied to the offline backend")]
    pub(crate) declared_latency: Duration,
    #[config(skip = "transferred to the host core")]
    pub(crate) fx_rack: crate::host::FxRack<S>,
    #[config(skip = "transferred to session output")]
    pub(crate) output: SessionOutput<S>,
    #[config(skip = "transferred to session state")]
    pub(crate) settings: Live<HostSettings, HostProtocol>,
    #[config(skip = "transferred to session state")]
    pub(crate) channel_config: ScopedConfig,
    #[config(skip = "transferred to session state")]
    pub(crate) declick_frames: NonZeroU32,
    #[config(skip = "transferred to the offline task")]
    pub(crate) max_block_frames: NonZeroU32,
    #[config(skip = "transferred to the offline task")]
    pub(crate) pools: PoolRegion<S>,
}

impl<S, O: HostOwner<S>> OfflineSessionTask<S, O>
where
    S: HasPool<f32>,
{
    fn answer_request(&mut self, request: RenderRequest) {
        let RenderRequest {
            position,
            frames,
            answer,
        } = request;
        let prepared = self.owner.prepare_offline();
        self.owner.begin_pass();
        self.posts.pass(&mut self.owner, true);
        let result = prepared
            .map_err(OfflineSessionError::Owner)
            .and_then(|()| self.render(position, frames));
        if result.is_ok() {
            self.owner.begin_pass();
            self.posts.pass(&mut self.owner, false);
        }
        drop(answer.send(result));
    }

    fn render(&mut self, position: u64, frames: u32) -> Result<SampleBuffer, OfflineSessionError> {
        let current = self.position.load(Ordering::Relaxed);
        if position != current {
            return Err(OfflineSessionError::CursorChanged {
                expected: position,
                actual: current,
            });
        }
        if frames == 0 || frames > self.max_block_frames.get() {
            return Err(OfflineSessionError::InvalidBlockFrames {
                requested: frames,
                maximum: self.max_block_frames.get(),
            });
        }
        let next = position
            .checked_add(u64::from(frames))
            .ok_or(OfflineSessionError::TimelineOverflow)?;
        let frames =
            usize::try_from(frames).map_err(|_| OfflineSessionError::SampleCountOverflow)?;
        let samples = frames
            .checked_mul(consts::CHANNELS)
            .ok_or(OfflineSessionError::SampleCountOverflow)?;
        let mut output = self.pools.get::<f32>();
        output
            .ensure_len(samples)
            .map_err(OfflineSessionError::Pool)?;
        self.owner
            .render_offline(position, frames, &mut output)
            .map_err(OfflineSessionError::Owner)?;
        self.position.store(next, Ordering::Release);
        Ok(output)
    }
}

type StartedOfflineTask<C> = (Arc<OfflineSessionClient<C>>, OfflineTaskHandle);

pub(crate) fn spawn<S, O>(
    dispatcher: &Dispatcher,
    task_config: TaskConfig,
    root: HostRoot,
    root_view: RootView,
    config: OfflineTaskConfig<S>,
    layer: impl FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
) -> Result<StartedOfflineTask<O::Command>, PlayError>
where
    S: HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S>,
{
    let OfflineTaskConfig {
        pools,
        max_block_frames,
        declick_frames,
        declared_latency,
        output,
        fx_rack,
        settings,
        channel_config,
    } = config;
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (postbox, mailbox) = mailbox();
    let position = Arc::new(AtomicU64::new(0));
    let published_position = Arc::downgrade(&position);
    let pending = dispatcher.reserve(task_config).map_err(|error| {
        PlayError::Internal(format!("offline session task reservation: {error}"))
    })?;
    let route = OfflineTaskRoute::new(&pending);
    let client = Arc::new(OfflineSessionClient::new(
        postbox,
        cmd_tx,
        route.clone(),
        published_position,
    ));
    let inbox: Arc<dyn DeckInbox> = client.clone();
    let factory = move |_| {
        let start = move |ctx: &mut SessionGraph,
                          rate: u32,
                          decks: &mut [crate::session::state::DeckNode],
                          _previous| {
            let rate = NonZeroU32::new(rate)
                .ok_or_else(|| "offline sample rate must be non-zero".to_owned())?;
            let backend = BackendConfig::builder()
                .block_frames(max_block_frames)
                .declared_latency(declared_latency)
                .sample_rate(rate)
                .build();
            OfflineStream::start(ctx, backend, decks)
                .map(|stream| SessionStream::Offline(Box::new(stream)))
                .map_err(|error| error.to_string())
        };
        let state = SessionState::new(
            root,
            root_view,
            SessionBufferConfig {
                max_block_frames: Some(max_block_frames),
                declick_frames: Some(declick_frames),
            },
            output,
            settings,
            channel_config,
            start,
        );
        OfflineSessionTask {
            cmd_rx,
            mailbox,
            owner: layer(HostCore::new(state, fx_rack, inbox)),
            position,
            shutdown_completion: None,
            posts: OwnerPosts::new(),
            max_block_frames,
            pools,
            marker: PhantomData,
        }
    };
    #[cfg(target_arch = "wasm32")]
    let task = route.start(pending, factory);
    #[cfg(not(target_arch = "wasm32"))]
    let task = OfflineTaskRoute::start(pending, factory);
    let task =
        task.map_err(|error| PlayError::Internal(format!("offline session task start: {error}")))?;
    Ok((client, task))
}

#[derive(Debug, Error)]
pub(crate) enum OfflineSessionError {
    #[error("offline channel count cannot be represented")]
    ChannelCountOverflow,
    #[error("offline render expected cursor {expected}, but the session is at {actual}")]
    CursorChanged { expected: u64, actual: u64 },
    #[error("offline graph failed: {0}")]
    Graph(String),
    #[error("offline block requests {requested} frames, maximum is {maximum}")]
    InvalidBlockFrames { requested: u32, maximum: u32 },
    #[error("offline owner failed: {0}")]
    Owner(PlayError),
    #[error("offline output pool failed: {0}")]
    Pool(kithara_bufpool::PoolError),
    #[error("offline sample count overflow")]
    SampleCountOverflow,
    #[error("offline session is gone")]
    SessionGone,
    #[error("offline timeline overflow")]
    TimelineOverflow,
}

impl<S, O: HostOwner<S>> Task for OfflineSessionTask<S, O>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    #[kithara::hang_watchdog]
    fn tick(&mut self) -> TickResult {
        self.owner.begin_pass();
        let mut progress = false;
        let mut requests: Vec<RenderRequest> = Vec::new();
        let mut stopped = false;
        loop {
            hang_tick!();
            match self.cmd_rx.try_recv() {
                Ok(OfflineMsg::Posted) => {
                    self.posts.drain(&mut self.owner, &mut self.mailbox);
                    progress = true;
                }
                Ok(OfflineMsg::Deck(message)) => {
                    message.run(&mut self.owner);
                    progress = true;
                }
                Ok(OfflineMsg::Render(request)) => {
                    requests.push(request);
                    progress = true;
                }
                Ok(OfflineMsg::Shutdown(completion)) => {
                    self.shutdown_completion = Some(completion);
                    stopped = true;
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    stopped = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                #[cfg(target_arch = "wasm32")]
                Err(_) => break,
            }
            hang_reset!();
        }
        self.posts.drain(&mut self.owner, &mut self.mailbox);
        if stopped {
            self.owner.release_open_tempo();
        }
        if requests.is_empty() {
            self.posts.pass(&mut self.owner, false);
        }
        for request in requests {
            hang_tick!();
            self.answer_request(request);
            hang_reset!();
        }
        if stopped {
            TickResult::Done
        } else if progress {
            TickResult::Progress
        } else {
            TickResult::Waiting
        }
    }
}
