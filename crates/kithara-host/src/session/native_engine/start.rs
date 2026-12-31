use std::task::Waker;

use kithara_bufpool::HasPool;
use kithara_command::{Live, answering_mailbox};
use kithara_platform::{
    maybe_send::MaybeSend,
    sync::{Arc, Mutex, mpsc},
    thread::spawn_named,
};

use super::{
    super::{
        decks::DeckInbox,
        queue::HostProtocol,
        state::{
            DeviceBackend, HostRoot, RootView, SessionBufferConfig, SessionState, SessionStream,
        },
    },
    SessionClient,
    engine::{SessionWake, engine_thread},
    stream::NativeStream,
};
use crate::{
    HostOwner, HostSettings, RealtimeOutput, consts,
    output_device::RealtimeStreamConfig,
    session::{context::SessionGraph, state::DeckNode},
};

pub(crate) fn spawn<S, O>(
    root: HostRoot,
    view: RootView,
    stream: RealtimeStreamConfig,
    channel_config: kithara_command::ScopedConfig,
    output: crate::rt::SessionOutput<S>,
    settings: Live<HostSettings, HostProtocol>,
    make_owner: impl FnOnce(SessionState<DeviceBackend, S>, Arc<dyn DeckInbox>) -> O
    + MaybeSend
    + 'static,
) -> Arc<SessionClient<O::Command>>
where
    S: HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S>,
{
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (postbox, mut mailbox) = answering_mailbox();
    mailbox.hold(Waker::from(Arc::new(SessionWake(Mutex::new(
        cmd_tx.clone(),
    )))));
    let client = Arc::new(SessionClient {
        postbox,
        cmd_tx: Mutex::new(cmd_tx),
    });
    let inbox: Arc<dyn DeckInbox> = client.clone();
    spawn_named("host-deck-session", move || {
        #[cfg(feature = "backend-cpal")]
        let max_sample_rate = output.max_sample_rate();
        let start =
            move |ctx: &mut SessionGraph,
                  rate: u32,
                  _decks: &mut [DeckNode],
                  _previous,
                  output_device: &mut crate::OutputDeviceSnapshot|
                  -> Result<SessionStream, crate::session::protocol::StreamStartError> {
                match stream.output {
                    #[cfg(feature = "backend-cpal")]
                    RealtimeOutput::Device => super::device::start_device(
                        ctx,
                        rate,
                        max_sample_rate,
                        stream.output_block_frames,
                        output_device,
                    ),
                    #[cfg(not(feature = "backend-cpal"))]
                    RealtimeOutput::Device => {
                        Err(crate::session::protocol::StreamStartError::terminal(
                            "native device output requires the backend-cpal feature",
                        ))
                    }
                    RealtimeOutput::Null => {
                        output_device.active = None;
                        NativeStream::start_paced(ctx, rate, stream.output_block_frames)
                            .map_err(crate::session::protocol::StreamStartError::recoverable)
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
        state.output_device.requested = stream.output_device;
        state.publish_root();
        state.delivery_delay = Some(consts::SESSION_PUMP_INTERVAL);
        engine_thread(&cmd_rx, mailbox, make_owner(state, inbox));
    });
    client
}
