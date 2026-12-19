use std::{marker::PhantomData, ops::Deref};

use kithara_bufpool::HasPool;
use kithara_command::{Live, Ticket, When};
use kithara_config::{ConfigOwner, Configure};
use kithara_effects::graphic_eq::BANDS;
use kithara_output::OutputGroup;
use kithara_platform::{maybe_send::MaybeSend, sync::Arc};
use kithara_play::{FxRackSnapshot, FxSlotChange, PlayError};
use kithara_signal::SessionFrame;
use kithara_warp::{BeatGrid, BeatGridId};

#[cfg(feature = "offline")]
use super::offline::OfflineRuntime;
use super::{
    HostConfig,
    platform::{Platform, PlatformResult},
};
use crate::{
    DeckControl, DeckId, HostCommand, HostCore, HostOwner, HostRegistration, HostSettings,
    HostSettingsChange,
    api::Tap,
    output_device::RealtimeStreamConfig,
    rt::MasterBandLevels,
    session::{HostDispatcher, HostRoot, RootView, SessionError, SessionSampleRate, ask},
};

/// The control endpoint of a deck held exclusively by a Host owner.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct HostOwned<D: DeckControl> {
    host_id: BeatGridId,
    #[field(get, copy)]
    id: DeckId,
    #[field(get)]
    control: D::Control,
    marker: PhantomData<fn() -> D>,
}

impl<D: DeckControl> Deref for HostOwned<D> {
    type Target = D::Control;

    fn deref(&self) -> &Self::Target {
        &self.control
    }
}

/// Posts owner commands to a Host's session from another task.
pub struct HostPoster<C> {
    dispatcher: Arc<dyn HostDispatcher<C>>,
}

impl<C> Clone for HostPoster<C> {
    fn clone(&self) -> Self {
        Self {
            dispatcher: Arc::clone(&self.dispatcher),
        }
    }
}

impl<C> HostPoster<C> {
    /// Posts an owner command and retains its answer ticket.
    ///
    /// # Errors
    /// Returns [`PlayError::SessionGone`] if the owner no longer accepts posts.
    pub fn send(&self, command: C) -> Result<Ticket<PlayError>, PlayError> {
        self.dispatcher.dispatch(command).map_err(Into::into)
    }
}

/// A handle whose session drives one canonical owner, optionally decorated.
pub struct Host<S: 'static, O: HostOwner<S> = HostCore<S>> {
    pub(in crate::host) dispatcher: Arc<dyn HostDispatcher<O::Command>>,
    pub(in crate::host) id: BeatGridId,
    pub(in crate::host) root_view: RootView,
    pub(in crate::host) _session: SessionRuntime<S, O>,
    pub(in crate::host) owns_session: bool,
}

pub(in crate::host) enum SessionRuntime<S, O: HostOwner<S>> {
    Realtime {
        _platform: Platform<S, O>,
    },
    #[cfg(feature = "offline")]
    Offline {
        platform: Platform<S, O>,
        runtime: OfflineRuntime<S, O>,
    },
}

#[cfg(feature = "offline")]
type OfflineSessionMut<'a, S, O> = (&'a Platform<S, O>, &'a mut OfflineRuntime<S, O>);

impl<S, O: HostOwner<S>> SessionRuntime<S, O> {
    #[cfg(feature = "offline")]
    pub(in crate::host) const fn offline_mut(&mut self) -> Option<OfflineSessionMut<'_, S, O>> {
        match self {
            Self::Offline { platform, runtime } => Some((platform, runtime)),
            Self::Realtime { .. } => None,
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(in crate::host) const fn platform(&self) -> &Platform<S, O> {
        match self {
            Self::Realtime { _platform } => _platform,
            #[cfg(feature = "offline")]
            Self::Offline { platform, .. } => platform,
        }
    }
}

pub(in crate::host) struct SessionRoot {
    pub(in crate::host) id: BeatGridId,
    pub(in crate::host) root: HostRoot,
    pub(in crate::host) view: RootView,
}

impl<S, O: HostOwner<S>> Host<S, O> {
    /// Posts an owner command and waits for its answer; the command names
    /// itself if no answer comes.
    ///
    /// # Errors
    /// Returns the owner's refusal, or [`PlayError::SessionGone`] if the owner
    /// stops or drops the post.
    pub fn ask<C: Into<O::Command>>(&self, command: C) -> Result<(), PlayError> {
        ask(&*self.dispatcher, command.into()).map_err(Into::into)
    }

    /// Attaches one output group to a session tap.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] with [`SessionError::TapActive`] when the
    /// tap already has a consumer, or [`SessionError::Graph`] on graph failure.
    /// Returns [`PlayError::SessionGone`] if the owner stops or drops the post.
    pub fn attach_outputs(&self, tap: Tap, outputs: OutputGroup) -> Result<(), PlayError> {
        self.ask(HostCommand::AttachOutputs { tap, outputs })
    }

    /// Allocates a fresh identity for a deck registered through this handle.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] with [`SessionError::BeatGridIdAllocation`]
    /// when the identity space is exhausted.
    pub fn deck_id(&self) -> Result<DeckId, PlayError> {
        DeckId::allocate().map_err(|error| SessionError::from(error).into())
    }

    /// Detaches the output group of a session tap.
    ///
    /// # Errors
    /// Returns [`PlayError::SessionGone`] if the owner stops or drops the post.
    pub fn detach_outputs(&self, tap: Tap) -> Result<(), PlayError> {
        self.ask(HostCommand::DetachOutputs { tap })
    }

    /// Sends a batch of session FX slot parameter changes to apply at `at`, whole or not at all.
    ///
    /// # Errors
    /// Returns [`PlayError::FxSlot`] for failed slot or parameter checks, or [`PlayError::Late`]/[`PlayError::Untimed`] for bad timing.
    /// Returns [`PlayError::Session`] when full, or [`PlayError::SessionGone`] if the owner stops.
    pub fn fx(&self, at: When<SessionFrame>, changes: Vec<FxSlotChange>) -> Result<(), PlayError> {
        self.ask(HostCommand::Fx { at, changes })
    }

    /// Transfers a fully constructed deck, retaining only its public control handle.
    ///
    /// # Errors
    /// Returns [`PlayError::Internal`] when deck identities are exhausted.
    /// Propagates the registration errors described by [`HostOwner::register`],
    /// or [`PlayError::SessionGone`] if the owner stops or drops the post.
    pub fn insert<D, Face: ?Sized>(&mut self, deck: D) -> Result<HostOwned<D>, PlayError>
    where
        D: DeckControl,
        O: HostRegistration<S, D, Face>,
    {
        let id = DeckId::allocate().map_err(|error| PlayError::Internal(error.to_string()))?;
        let control = deck.control();
        self.ask(HostCommand::Register {
            id,
            deck: O::into_deck(deck),
        })?;
        Ok(HostOwned {
            host_id: self.id,
            id,
            control,
            marker: PhantomData,
        })
    }

    /// Restarts the owner's route while retaining its held decks.
    ///
    /// # Errors
    /// Returns [`PlayError::Session`] with [`SessionError::RestartFailed`] if
    /// the backend or graph fails to restart. Returns [`PlayError::SessionGone`]
    /// if the owner stops or drops the post.
    pub fn invalidate_audio_route<R: Into<String>>(&self, reason: R) -> Result<(), PlayError> {
        tracing::debug!(reason = %reason.into(), "host route restart requested");
        self.ask(HostCommand::Restart)
    }

    /// Reopens the realtime route on the session owner's thread.
    ///
    /// # Errors
    /// Returns an error if the owner stops or the output cannot be reopened.
    pub fn set_output_device(
        &self,
        selection: crate::OutputDeviceSelection,
    ) -> Result<(), PlayError> {
        self.ask(HostCommand::SetOutputDevice(selection))
    }

    /// Whether the session is driven by offline render requests.
    #[must_use]
    pub const fn is_offline(&self) -> bool {
        match &self._session {
            SessionRuntime::Realtime { .. } => false,
            #[cfg(feature = "offline")]
            SessionRuntime::Offline { .. } => true,
        }
    }

    pub(in crate::host) fn owner(
        id: BeatGridId,
        root_view: RootView,
        dispatcher: Arc<dyn HostDispatcher<O::Command>>,
        session: SessionRuntime<S, O>,
    ) -> Self {
        Self {
            id,
            root_view,
            dispatcher,
            _session: session,
            owns_session: true,
        }
    }

    /// A poster for tasks that hold no handle to this Host.
    #[must_use]
    pub fn poster(&self) -> HostPoster<O::Command> {
        HostPoster {
            dispatcher: Arc::clone(&self.dispatcher),
        }
    }

    /// Closes and releases a deck on the canonical owner thread.
    ///
    /// Removing the last live deck stops the output and settles without a render.
    /// An offline owner also settles other decks between processor turns, with no
    /// extra render; surviving decks remain available.
    ///
    /// # Errors
    /// [`PlayError::ForeignSession`] for another host's deck, or
    /// [`PlayError::Session`] with [`SessionError::DeckNotFound`] when it is
    /// missing. Propagates close refusal, [`PlayError::Closed`] for a retired
    /// channel, [`PlayError::Internal`] for scope retirement, and graph errors on
    /// the final deck. [`PlayError::SessionGone`] if the owner stops or drops the post.
    pub fn remove<D: DeckControl>(&mut self, deck: &HostOwned<D>) -> Result<(), PlayError> {
        self.validate_removal(deck)?;
        self.ask(HostCommand::Release(deck.id()))
    }

    /// Posts an owner command and retains its answer ticket.
    /// Ordinary answers confirm admission; Release waits for scope retirement.
    /// Timed effects publish on executor receipts.
    ///
    /// # Errors
    /// Returns [`PlayError::SessionGone`] if the owner no longer accepts posts.
    pub fn send(&self, command: O::Command) -> Result<Ticket<PlayError>, PlayError> {
        self.dispatcher.dispatch(command).map_err(Into::into)
    }

    pub(in crate::host) fn session_root(
        settings: HostSettings,
        levels: Option<MasterBandLevels>,
    ) -> Result<SessionRoot, PlayError> {
        let id = BeatGridId::allocate().map_err(SessionError::from)?;
        let root = HostRoot::new(id, settings.sample_rate());
        let view = RootView::new(&root, settings, levels);
        Ok(SessionRoot { id, root, view })
    }

    fn validate_removal<D: DeckControl>(&self, deck: &HostOwned<D>) -> Result<(), PlayError> {
        if deck.host_id != self.id {
            return Err(PlayError::ForeignSession);
        }
        if !self.root_view.holds(deck.id()) {
            return Err(SessionError::DeckNotFound(deck.id()).into());
        }
        Ok(())
    }

    delegate::delegate! {
        to self.root_view {
            /// Published parameter values and domains of the session FX slots.
            #[must_use]
            pub fn fx_snapshot(&self) -> FxRackSnapshot;
            /// Whether the session holds no deck.
            #[must_use]
            pub fn is_empty(&self) -> bool;
            /// The last output route published by the owner.
            #[must_use]
            pub fn output_device(&self) -> crate::OutputDeviceSnapshot;
            /// The measured output rate and the settings' requested rate.
            #[must_use]
            #[call(sample_rate)]
            pub fn output_sample_rate(&self) -> SessionSampleRate;
            /// The deepest gain reduction the session limiter applied since the last call, in positive decibels.
            /// Zero when none applied, off, or silent. Each call starts the next interval.
            #[must_use]
            pub fn take_limiter_reduction(&self) -> f32;
            /// The largest absolute sample in each band of the master EQ since the last call, in ascending frequency order.
            /// `None` while the confirmed Enabled of the EQ is 0 or the master chain carries no band level reader. Each call starts the next interval.
            #[must_use]
            pub fn take_master_band_levels(&self) -> Option<[f32; BANDS]>;
        }
    }
}

impl<S, O> Host<S, O>
where
    S: HasPool<f32> + Send + Sync + 'static,
    O: HostOwner<S>,
{
    /// Creates a Host whose session drives the decorated base owner.
    ///
    /// # Errors
    /// Returns [`PlayError::InvalidParameter`] for invalid settings, a
    /// `max_sample_rate` above 768 kHz, or a starting `sample_rate` above
    /// `max_sample_rate`. Returns [`PlayError::Session`] with
    /// [`SessionError::BeatGridIdAllocation`] when identities are exhausted.
    /// Browser graph or stream startup failures also return [`PlayError::Session`].
    /// Offline task reservation or startup failures return [`PlayError::Internal`].
    pub fn layered<L>(config: HostConfig<S>, layer: L) -> Result<Self, PlayError>
    where
        L: FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
    {
        let channel_config = config.channel_config();
        let session_output = config.session_output()?;
        let levels = config.master_band_levels();
        match config {
            HostConfig::Realtime {
                output,
                output_device,
                output_block_frames,
                settings,
                ..
            } => {
                let settings = Live::new(settings)?;
                let root = Self::session_root(*settings.config(), levels)?;
                root.view.publish_fx(&session_output.fx_snapshot());
                let (dispatcher, platform) = Platform::realtime(
                    root.root,
                    root.view.clone(),
                    RealtimeStreamConfig {
                        output,
                        output_device,
                        output_block_frames,
                    },
                    channel_config,
                    session_output,
                    settings,
                    layer,
                )
                .resolve()?;
                Ok(Self::owner(
                    root.id,
                    root.view,
                    dispatcher,
                    SessionRuntime::Realtime {
                        _platform: platform,
                    },
                ))
            }
            #[cfg(feature = "offline")]
            config @ HostConfig::Offline { .. } => {
                let root = Self::session_root(config.settings(), levels)?;
                root.view.publish_fx(&session_output.fx_snapshot());
                let (dispatcher, platform, runtime) = Platform::offline(
                    config,
                    session_output,
                    (root.root, root.view.clone()),
                    layer,
                )?;
                Ok(Self::owner(
                    root.id,
                    root.view,
                    dispatcher,
                    SessionRuntime::Offline { platform, runtime },
                ))
            }
        }
    }
}

impl<S> Host<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Creates a realtime or offline Host with its base owner.
    ///
    /// # Errors
    /// Returns [`PlayError::InvalidParameter`] for invalid settings, a
    /// `max_sample_rate` above 768 kHz, or a starting `sample_rate` above
    /// `max_sample_rate`. Returns [`PlayError::Session`] for exhausted identities
    /// or browser startup failures, and [`PlayError::Internal`] for offline task
    /// reservation or startup failures.
    pub fn new(config: HostConfig<S>) -> Result<Self, PlayError> {
        Self::layered(config, |core| core)
    }
}

impl<S, O: HostOwner<S>> Configure<HostSettingsChange> for Host<S, O> {
    type At = When<SessionFrame>;
    type Config = HostSettings;
    type Error = PlayError;
    type Output = ();

    /// Answers after the owner accepts and sends the change.
    /// Settings remain confirmed state, published on the executor receipt.
    fn configure(&self, change: HostSettingsChange, at: Self::At) -> Result<(), PlayError> {
        self.ask(HostCommand::Configure(change, at))
    }

    fn settings(&self) -> HostSettings {
        self.root_view.settings()
    }
}

impl<S, O: HostOwner<S>> Drop for Host<S, O> {
    fn drop(&mut self) {
        if self.owns_session {
            self.dispatcher.shutdown();
        }
    }
}

impl<S: Send + Sync + 'static, O: HostOwner<S>> BeatGrid for Host<S, O> {
    fn id(&self) -> BeatGridId {
        self.id
    }

    fn snapshot(&self) -> kithara_warp::BeatGridSnapshot {
        self.root_view.grid()
    }
}
