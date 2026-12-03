use std::{num::NonZeroU32, task::Waker};

use kithara_bufpool::HasPool;
use kithara_command::{Live, mailbox};
use kithara_platform::{
    maybe_send::MaybeSend,
    sync::{Arc, Mutex, mpsc},
    thread::spawn_named,
};
use tracing::debug;

use super::{
    super::{
        decks::DeckInbox,
        queue::HostProtocol,
        state::{HostRoot, RootView, SessionBufferConfig, SessionState, SessionStream},
    },
    SessionClient,
    config::cpal_config,
    device::AcquiredOutput,
    engine::{SessionWake, engine_thread},
    stream::NativeStream,
};
use crate::{
    HostCore, HostOwner, HostSettings, RealtimeOutput, consts,
    host::RealtimeStreamConfig,
    rt::SessionOutput,
    session::{context::SessionGraph, state::DeckNode},
};

pub(crate) fn spawn<S, O>(
    root: HostRoot,
    view: RootView,
    stream: RealtimeStreamConfig,
    channel_config: kithara_command::ScopedConfig,
    output: SessionOutput<S>,
    settings: Live<HostSettings, HostProtocol>,
    layer: impl FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
) -> Arc<SessionClient<O::Command>>
where
    S: HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S>,
{
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (postbox, mut mailbox) = mailbox();
    mailbox.hold(Waker::from(Arc::new(SessionWake(Mutex::new(
        cmd_tx.clone(),
    )))));
    let client = Arc::new(SessionClient {
        postbox,
        cmd_tx: Mutex::new(cmd_tx),
    });
    let inbox: Arc<dyn DeckInbox> = client.clone();
    spawn_named("host-deck-session", move || {
        let start = move |ctx: &mut SessionGraph, rate: u32, decks: &mut [DeckNode], _previous| {
            match stream.output {
                RealtimeOutput::Device => {
                    start_stream_cpal(ctx, rate, stream.output_block_frames, decks)
                }
                RealtimeOutput::Null => {
                    NativeStream::start_paced(ctx, rate, stream.output_block_frames)
                }
            }
            .map(|backend| SessionStream::Realtime {
                _backend: Box::new(backend),
            })
        };
        let mut state = SessionState::new(
            root,
            view,
            SessionBufferConfig {
                max_block_frames: stream.output_block_frames,
                declick_frames: None,
            },
            output,
            settings,
            channel_config,
            start,
        );
        state.delivery_delay = Some(consts::SESSION_PUMP_INTERVAL);
        engine_thread(&cmd_rx, mailbox, layer(HostCore::new(state, inbox)));
    });
    client
}

fn start_stream_cpal(
    ctx: &mut SessionGraph,
    sample_rate: u32,
    output_block_frames: Option<NonZeroU32>,
    _decks: &mut [DeckNode],
) -> Result<NativeStream, String> {
    debug!(sample_rate, "starting cpal stream");
    let device = AcquiredOutput::new(&cpal_config(sample_rate, output_block_frames))?.open()?;
    device.reserve_processor()?;
    ctx.cycle_detected().map_err(|error| error.to_string())?;
    if ctx.is_active() {
        return Err(firewheel::error::ActivateError::AlreadyActive.to_string());
    }
    let processor = ctx
        .activate(device.info)
        .map_err(|error| error.to_string())?;
    device.start(processor)
}
