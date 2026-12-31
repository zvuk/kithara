use std::task::Waker;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_command::{Mailbox, Postbox, Ticket, When, mailbox};
use kithara_play::{
    DeckControl, DeckEqChange, DeckFxChange, DeckMixSettingsChange, DeckPass, HostedDeck, Outbox,
    PlayError, PlayWorker, Position, SourceBinding, SourceLifetime, TrackReceipt,
};
use kithara_render::rt::{DeckMixerConfig, DeckSource, PreparedSource, SourceLayout, StreamShape};
use kithara_signal::SessionFrame;

/// Builds the stereo source of an instrument for one deck.
pub trait PrepareInstrument<S, Seq>: Send + 'static {
    /// The planar stereo producer of the instrument.
    type Source: DeckSource + Send + 'static;

    /// Prepares the source for the negotiated stream.
    ///
    /// # Errors
    /// Returns why the instrument cannot serve this stream.
    fn prepare(
        self,
        sequencer: Seq,
        shape: StreamShape,
        pools: &PoolRegion<S>,
    ) -> Result<(Self::Source, SourceLayout), PlayError>;
}

/// A strip command of an instrument deck.
pub enum InstrumentCommand {
    Mix(When<SessionFrame>, DeckMixSettingsChange),
    Eq(When<SessionFrame>, DeckEqChange),
    Fx(When<SessionFrame>, Vec<DeckFxChange>),
}

/// A deck whose source is one prepared instrument. It holds no track slots.
pub struct InstrumentDeck<Seq, Inst> {
    producer: Option<(Seq, Inst)>,
    prepared: bool,
    config: DeckMixerConfig,
    binding: SourceBinding,
    posts: Postbox<InstrumentCommand, PlayError>,
    inbox: Mailbox<InstrumentCommand, PlayError>,
}

/// The control of an instrument deck's strip.
#[derive(Clone)]
pub struct InstrumentControl {
    lifetime: SourceLifetime,
    posts: Postbox<InstrumentCommand, PlayError>,
}

impl<Seq, Inst> InstrumentDeck<Seq, Inst> {
    /// Builds the deck of `instrument` driven by `sequencer`.
    ///
    /// # Errors
    /// Returns `InvalidSource` when `config` reserves track slots: an
    /// instrument holds none.
    pub fn try_new(
        sequencer: Seq,
        instrument: Inst,
        config: DeckMixerConfig,
    ) -> Result<Self, PlayError> {
        if config.slots().get() != 0 {
            return Err(PlayError::InvalidSource);
        }
        let (posts, inbox) = mailbox();
        Ok(Self {
            producer: Some((sequencer, instrument)),
            prepared: false,
            config,
            binding: SourceBinding::new(),
            posts,
            inbox,
        })
    }
}

impl InstrumentControl {
    /// Posts a mix change of the strip.
    ///
    /// # Errors
    /// Returns `StaleGeneration` once the source retired and `Closed` when the
    /// deck left.
    pub fn post_mix(
        &self,
        at: When<SessionFrame>,
        change: DeckMixSettingsChange,
    ) -> Result<Ticket<PlayError>, PlayError> {
        self.post(InstrumentCommand::Mix(at, change))
    }

    /// Posts an EQ change of the strip.
    ///
    /// # Errors
    /// Returns `StaleGeneration` once the source retired and `Closed` when the
    /// deck left.
    pub fn post_eq(
        &self,
        at: When<SessionFrame>,
        change: DeckEqChange,
    ) -> Result<Ticket<PlayError>, PlayError> {
        self.post(InstrumentCommand::Eq(at, change))
    }

    /// Posts FX route changes of the strip.
    ///
    /// # Errors
    /// Returns `StaleGeneration` once the source retired and `Closed` when the
    /// deck left.
    pub fn post_fx(
        &self,
        at: When<SessionFrame>,
        changes: Vec<DeckFxChange>,
    ) -> Result<Ticket<PlayError>, PlayError> {
        self.post(InstrumentCommand::Fx(at, changes))
    }

    /// An instrument holds no media position.
    ///
    /// # Errors
    /// Returns `Unsupported` and `StaleGeneration` once the source retired.
    pub fn seek(&self, _position: Position) -> Result<(), PlayError> {
        self.lifetime.check()?;
        Err(PlayError::Unsupported)
    }

    fn post(&self, command: InstrumentCommand) -> Result<Ticket<PlayError>, PlayError> {
        self.lifetime.check()?;
        self.posts.post(command).map_err(|_| PlayError::Closed)
    }
}

impl<Seq, Inst> DeckControl for InstrumentDeck<Seq, Inst> {
    type Control = InstrumentControl;

    fn control(&self) -> Self::Control {
        InstrumentControl {
            lifetime: self.binding.lifetime(),
            posts: self.posts.clone(),
        }
    }
}

impl<S, Seq, Inst> HostedDeck<S> for InstrumentDeck<Seq, Inst>
where
    S: HasPool<f32> + Send + Sync + 'static,
    Seq: Send + 'static,
    Inst: PrepareInstrument<S, Seq>,
{
    fn close(&mut self, _out: &mut Outbox<'_>) -> Result<(), PlayError> {
        for post in self.inbox.drain() {
            post.answer.answer(Err(PlayError::Closed));
        }
        Ok(())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        for post in self.inbox.drain() {
            let applied = match post.command {
                InstrumentCommand::Mix(at, change) => out.mix(at, change).map(|_| ()),
                InstrumentCommand::Eq(at, change) => out.eq_at(at, vec![change]).map(|_| ()),
                InstrumentCommand::Fx(at, changes) => out.fx(at, &changes).map(|_| ()),
            };
            post.answer.answer(applied);
        }
    }

    delegate::delegate! {
        to self.inbox {
            fn hold(&mut self, waker: Waker);
            fn release(&mut self);
        }
    }

    fn mixer_config(&self) -> DeckMixerConfig {
        self.config
    }

    fn settle(&mut self, _receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn tick(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        self.prepared || self.producer.is_some()
    }

    fn worker(&self) -> Option<&PlayWorker<S>> {
        None
    }

    fn source_binding(&mut self) -> Option<&mut SourceBinding> {
        Some(&mut self.binding)
    }

    fn prepare_source(
        &mut self,
        shape: StreamShape,
        pools: &PoolRegion<S>,
    ) -> Result<Option<PreparedSource>, PlayError> {
        let Some((sequencer, producer)) = self.producer.take() else {
            return Err(PlayError::InvalidSource);
        };
        let (source, layout) = producer.prepare(sequencer, shape, pools)?;
        self.prepared = true;
        Ok(Some(PreparedSource {
            layout,
            source: Box::new(source),
        }))
    }
}
