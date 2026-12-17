use std::{num::NonZeroU32, task::Waker};

use kithara_bufpool::PoolRegion;
use kithara_command::Live;
use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, LimiterConfig,
};
use kithara_platform::sync::{Arc, Mutex, mpsc};
use kithara_play::{
    DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, PlayWorkerConfig, TrackReceipt,
};
use kithara_render::rt::DeckMixerConfig;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::BeatGridId;

use crate::{
    HostCommand, HostCore, HostOwner, HostSettings,
    rt::{FxRack, SessionOutput},
    session::{
        decks::{DeckInbox, DeckMsg},
        graph,
        state::{
            DeviceBackend, HostRoot, OutputPhase, RootView, SessionBufferConfig, SessionState,
            SessionStream,
        },
    },
};

const OFFLINE_BLOCK: usize = 512;
const QUIET_RENDERS: u64 = 4;

#[derive(Clone, Copy)]
struct Silent;

impl DeckEffect for Silent {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, _: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for channel in wet {
            channel.fill(0.0);
        }
    }

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

impl FxSlot<TestPools> for Silent {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<TestPools>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Self))
    }
}

struct QuietDeck {
    worker: PlayWorker<TestPools>,
}

impl QuietDeck {
    fn new() -> Self {
        Self {
            worker: PlayWorker::new(PlayWorkerConfig::builder(pools()).build()),
        }
    }
}

impl HostedDeck<TestPools> for QuietDeck {
    fn close(&mut self, _: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn hold(&mut self, _: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::default()
    }

    fn release(&mut self) {}

    fn settle(&mut self, _: TrackReceipt<'_>, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn tick(&mut self, _: DeckPass<'_>, _: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        false
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        Some(&self.worker)
    }
}

struct RackHost {
    owner: HostCore<TestPools, QuietDeck>,
    _messages: mpsc::Receiver<DeckMsg>,
}

impl RackHost {
    fn new() -> Self {
        let rate = NonZeroU32::new(44_100).expect("fixture rate");
        let root = HostRoot::new(BeatGridId::allocate().expect("fixture grid"), rate);
        let settings = HostSettings::builder().sample_rate(rate).build();
        let root_view = RootView::new(&root, settings);
        let fx_rack: FxRack<TestPools> = vec![Arc::new(Silent)];
        let state = SessionState::<DeviceBackend, TestPools>::new(
            root,
            root_view,
            SessionBufferConfig::default(),
            SessionOutput::new(
                LimiterConfig::default(),
                fx_rack,
                crate::consts::DEFAULT_MAX_SAMPLE_RATE,
                rate,
                pools(),
            )
            .expect("fixture output"),
            Live::new(settings).expect("fixture settings"),
            crate::HostConfig::builder(pools())
                .settings(settings)
                .build()
                .channel_config(),
            |context, rate, decks, _previous, _output_device| {
                crate::session::offline::mock::start(context, rate, decks)
            },
        );
        let (sender, messages) = mpsc::channel();
        let inbox = Arc::new(Inbox(Mutex::new(sender)));
        Self {
            owner: HostCore::new(state, inbox),
            _messages: messages,
        }
    }

    fn settle(&mut self) {
        self.owner.begin_pass();
        self.owner.pass();
    }
}

struct Inbox(Mutex<mpsc::Sender<DeckMsg>>);

impl DeckInbox for Inbox {
    fn post(&self, message: DeckMsg) -> Result<(), PlayError> {
        self.0.lock().send(message).map_err(|_| PlayError::Closed)
    }
}

fn suspend_output(host: &mut RackHost) {
    graph::idle(&mut host.owner.session).expect("running output suspends");
    host.owner.session.output_phase = OutputPhase::Suspended;
    host.owner.session.stream_activity = crate::session::activity::StreamActivity::default();
    host.owner.session.publish_root();
}

fn render_quiet(host: &mut RackHost, position: u64) {
    let mut output = vec![0.0; OFFLINE_BLOCK * 2];
    host.owner
        .render_offline(position, OFFLINE_BLOCK, &mut output)
        .expect("quiet render stays prepared");
}

#[kithara::test]
fn closing_the_last_deck_of_a_suspended_fx_rack_idles_without_a_restart() {
    let mut host = RackHost::new();
    let id = BeatGridId::allocate().expect("deck");
    host.owner
        .apply(HostCommand::Register {
            id,
            deck: Box::new(QuietDeck::new()),
        })
        .expect("deck joins the rack");
    assert!(
        !host.owner.session.session_send_node_ids.is_empty(),
        "the rack installs a shared send"
    );
    suspend_output(&mut host);
    assert_eq!(host.owner.session.output_phase, OutputPhase::Suspended);
    assert!(host.owner.session.stream.is_none());
    assert!(host.owner.session.ctx.is_some());

    host.owner
        .apply(HostCommand::Close(id))
        .expect("the last deck closes");
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "closing the last deck while output is suspended and the FX rack is nonempty idles it"
    );
    host.settle();
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "the pass after close must not raise RestartFailed(NoContext)"
    );
    host.settle();
    assert_eq!(
        host.owner.session.output_phase,
        OutputPhase::Idle,
        "a later pass must not raise RestartFailed(NoContext)"
    );
}

#[kithara::test]
fn an_offline_fx_rack_with_no_decks_stays_prepared_through_quiet_renders() {
    let mut host = RackHost::new();
    host.owner.prepare_offline().expect("prepare");
    assert!(
        matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "prepare installs the offline stream"
    );
    assert!(
        !host.owner.session.session_send_node_ids.is_empty(),
        "the rack installs a shared send before any deck"
    );
    host.settle();
    assert!(
        host.owner.session.ctx.is_some()
            && matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "a pass before any render drops the prepared rack: phase={:?} stream={} ctx={}",
        host.owner.session.output_phase,
        host.owner.session.stream.is_some(),
        host.owner.session.ctx.is_some()
    );
    for index in 0..QUIET_RENDERS {
        render_quiet(
            &mut host,
            index * u64::try_from(OFFLINE_BLOCK).expect("block"),
        );
        host.settle();
        assert!(
            host.owner.session.ctx.is_some()
                && matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
            "quiet render {index} drops the prepared rack: phase={:?}",
            host.owner.session.output_phase
        );
    }
    assert!(
        matches!(host.owner.session.stream, Some(SessionStream::Offline(_))),
        "quiet renders drop the prepared offline stream"
    );
    assert!(
        host.owner.session.ctx.is_some(),
        "quiet renders drop the prepared offline context"
    );
    render_quiet(
        &mut host,
        QUIET_RENDERS * u64::try_from(OFFLINE_BLOCK).expect("block"),
    );
}
