use std::{
    marker::PhantomData,
    task::{Wake, Waker},
};

use kithara_bufpool::HasPool;
use kithara_command::{Live, ScopedConfig, answering_mailbox};
use kithara_platform::{
    maybe_send::MaybeSend,
    sync::{Arc, Mutex, Notify},
    thread::{assert_main_thread, is_main_thread},
    time::sleep,
    tokio::{select, task::spawn as spawn_task},
};

use crate::{
    HostOwner, HostSettings, PlayError,
    consts::SESSION_PUMP_INTERVAL,
    session::{
        decks::{DeckInbox, DeckMsg},
        dispatch::OwnerPosts,
        protocol::{
            HostDispatchError, HostDispatcher, HostMailbox, HostPostbox, HostTicket,
            StreamStartError, not_taken,
        },
        queue::HostProtocol,
        state::{
            DeviceBackend, HostRoot, RootView, SessionBufferConfig, SessionState, SessionStream,
            ensure_ctx,
        },
    },
};

pub(crate) type WebSessionState<O> = Arc<Mutex<Option<O>>>;

pub(crate) struct HostRoute<C> {
    pub(crate) postbox: HostPostbox<C>,
    mailbox: Mutex<Option<HostMailbox<C>>>,
    posts: Mutex<OwnerPosts<C>>,
    pub(crate) wake: Arc<HostWake>,
}

pub(crate) struct HostWake {
    notify: Arc<Notify>,
    decks: Mutex<Vec<DeckMsg>>,
}

struct DeckWake {
    host: Arc<HostWake>,
    message: DeckMsg,
}

impl Wake for DeckWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        drop(self.host.post(self.message));
    }
}

impl HostWake {
    pub(crate) fn notified(&self) -> impl std::future::Future<Output = ()> {
        self.notify.notified()
    }
}

impl Wake for HostWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.notify.notify_one();
    }
}

impl DeckInbox for HostWake {
    fn post(&self, message: DeckMsg) -> Result<(), PlayError> {
        self.decks.lock().push(message);
        self.notify.notify_one();
        Ok(())
    }

    fn waker(self: Arc<Self>, message: DeckMsg) -> Waker {
        Waker::from(Arc::new(DeckWake {
            message,
            host: self,
        }))
    }
}

impl<C> HostRoute<C> {
    pub(crate) fn new(postbox: HostPostbox<C>, mut mailbox: HostMailbox<C>) -> Self {
        let wake = Arc::new(HostWake {
            notify: Arc::new(Notify::new()),
            decks: Mutex::new(Vec::new()),
        });
        mailbox.hold(Waker::from(wake.clone()));
        Self {
            postbox,
            mailbox: Mutex::new(Some(mailbox)),
            posts: Mutex::new(OwnerPosts::new()),
            wake,
        }
    }

    pub(crate) fn close(&self) {
        self.mailbox.lock().take();
        *self.posts.lock() = OwnerPosts::new();
        self.wake.decks.lock().clear();
        self.wake.notify.notify_one();
    }

    pub(crate) fn drain<S, O: HostOwner<S, Command = C>>(
        &self,
        state: &WebSessionState<O>,
    ) -> bool {
        assert_main_thread("host web pass");
        let mut state = state.lock();
        let Some(owner) = state.as_mut() else {
            return false;
        };
        owner.begin_pass();
        let mut posts = self.posts.lock();
        if let Some(mailbox) = self.mailbox.lock().as_mut() {
            posts.drain(owner, mailbox);
        }
        let messages = std::mem::take(&mut *self.wake.decks.lock());
        for message in messages {
            message.run(owner);
        }
        posts.pass(owner, true);
        true
    }
}

enum SessionHost<C, O> {
    Local {
        state: WebSessionState<O>,
        route: Arc<HostRoute<C>>,
    },
    Remote,
}

pub(crate) struct SessionClient<S, O: HostOwner<S>> {
    postbox: HostPostbox<O::Command>,
    host: SessionHost<O::Command, O>,
    marker: PhantomData<fn() -> S>,
}

impl<S, O: HostOwner<S>> HostDispatcher<O::Command> for SessionClient<S, O> {
    fn can_wait_for_owner(&self) -> bool {
        !is_main_thread()
    }

    fn dispatch(&self, command: O::Command) -> Result<HostTicket, HostDispatchError> {
        let ticket = self.postbox.post(command).map_err(not_taken)?;
        if let SessionHost::Local { state, route } = &self.host {
            route.drain::<S, O>(state);
        }
        Ok(ticket)
    }

    fn shutdown(&self) {
        if let SessionHost::Local { state, route } = &self.host {
            route.close();
            state.lock().take();
        }
    }
}

pub(crate) fn spawn<S, O>(
    root: HostRoot,
    view: RootView,
    output_device: crate::OutputDeviceSelection,
    channel_config: ScopedConfig,
    output: crate::rt::SessionOutput<S>,
    settings: Live<HostSettings, HostProtocol>,
    make_owner: impl FnOnce(SessionState<DeviceBackend, S>, Arc<dyn DeckInbox>) -> O
    + MaybeSend
    + 'static,
) -> Result<
    (
        Arc<dyn HostDispatcher<O::Command>>,
        WebSessionState<O>,
        Arc<HostRoute<O::Command>>,
    ),
    PlayError,
>
where
    S: HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S>,
{
    assert_main_thread("host web spawn");
    let (postbox, mailbox) = answering_mailbox();
    let route = Arc::new(HostRoute::new(postbox.clone(), mailbox));
    let mut session = SessionState::new(
        root,
        view,
        SessionBufferConfig::default(),
        output,
        settings,
        channel_config,
        |ctx, rate, decks, previous, output_device| {
            let stream = super::web_output::WebOutput::start::<S>(ctx, rate, decks, previous)
                .map(|backend| SessionStream::Realtime { _backend: backend })
                .inspect_err(|_| output_device.unavailable())?;
            if matches!(ctx.output_ready(), Ok(true)) {
                output_device.commit_fallback();
            }
            Ok::<_, StreamStartError>(stream)
        },
    );
    session.output_device.requested = output_device;
    session.delivery_delay = Some(SESSION_PUMP_INTERVAL);
    session.retains_output = true;
    ensure_ctx(&mut session)?;
    let inbox: Arc<dyn DeckInbox> = route.wake.clone();
    let state = Arc::new(Mutex::new(Some(make_owner(session, inbox))));
    let dispatcher = Arc::new(SessionClient {
        postbox,
        host: SessionHost::Local {
            state: state.clone(),
            route: route.clone(),
        },
        marker: PhantomData,
    });
    let pump_state = state.clone();
    let pump_route = route.clone();
    drop(spawn_task(async move {
        loop {
            select! {
                _ = pump_route.wake.notified() => {},
                _ = sleep(SESSION_PUMP_INTERVAL) => {},
            }
            if !pump_route.drain::<S, O>(&pump_state) {
                break;
            }
        }
    }));
    Ok((dispatcher, state, route))
}

pub(crate) fn remote<S: 'static, O: HostOwner<S>>(
    postbox: HostPostbox<O::Command>,
) -> Arc<dyn HostDispatcher<O::Command>> {
    Arc::new(SessionClient::<S, O> {
        postbox,
        host: SessionHost::Remote,
        marker: PhantomData,
    })
}
