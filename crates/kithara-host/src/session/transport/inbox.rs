use firewheel::{
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcessStatus,
    },
};
use kithara_command::{LevelInbox, Protocol, ScopeId, ScopedInbox};
use kithara_render::bridge::{DeckProtocol, DeckRefusal, SessionInbox};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;
use ringbuf::{
    HeapCons, HeapProd,
    traits::{Consumer, Producer},
};
#[cfg(feature = "offline")]
use ringbuf::{HeapRb, traits::Split};

use super::{TransportProcessError, TransportState};
use crate::session::queue::HostProtocol;

pub(crate) type HostInbox = ScopedInbox<HostProtocol, DeckProtocol>;

/// The offline owner holds the sole inbox between processor turns.
#[cfg(feature = "offline")]
pub(crate) struct OfflineInbox {
    inbox: Option<HostInbox>,
    to_processor: HeapProd<(HostInbox, usize)>,
    from_processor: HeapCons<HostInbox>,
}

pub(crate) struct InboxExchange {
    pub(super) to_owner: HeapProd<HostInbox>,
    pub(super) from_owner: HeapCons<(HostInbox, usize)>,
    pub(super) remaining_frames: usize,
}

pub(super) fn prepare_root(
    inbox: Option<&mut HostInbox>,
    start: SessionFrame,
    epoch: SessionEpoch,
    continuity: Result<(), TransportProcessError>,
) {
    if let Some(inbox) = inbox {
        inbox.root().prepare_timed(start, |timed| {
            continuity?;
            for part in timed.commands() {
                part.validate_epoch(epoch)?;
            }
            Ok(())
        });
    }
}

pub(super) fn retire_abandoned_scopes(
    inbox: &mut HostInbox,
    abandoned: Option<&mut HeapCons<ScopeId>>,
) {
    let Some(abandoned) = abandoned else {
        return;
    };
    while let Some(id) = abandoned.try_pop() {
        inbox.drain();
        if let Some(scope) = inbox.scope(id)
            && scope.is_closing()
        {
            scope.retire();
        }
    }
}

fn level_quiescent<P: Protocol<Clock = SessionFrame>>(
    level: &LevelInbox<'_, P>,
    start: SessionFrame,
) -> bool {
    !level.is_closing()
        && level.frames_until_due(start).is_none()
        && !level.has_deferred()
        && !level.has_committed()
}

impl TransportState {
    pub(super) fn acquire_inbox(&mut self) -> Result<(), TransportProcessError> {
        if self.inbox.is_none()
            && let Some(exchange) = &mut self.inbox_exchange
            && let Some((inbox, frames)) = exchange.from_owner.try_pop()
        {
            self.inbox = Some(inbox);
            exchange.remaining_frames = frames;
        }
        self.inbox
            .as_ref()
            .map(|_| ())
            .ok_or(TransportProcessError::MissingState)
    }

    pub(super) fn inbox_quiescent(&mut self, start: SessionFrame) -> bool {
        let Some(inbox) = &mut self.inbox else {
            return false;
        };
        let mut quiet = level_quiescent(&inbox.root(), start);
        inbox.visit_scopes(|level| quiet &= level_quiescent(&level, start));
        quiet
    }

    #[cfg(feature = "offline")]
    pub(crate) fn park_offline_inbox(&mut self) -> Result<OfflineInbox, TransportProcessError> {
        self.acquire_inbox()?;
        let inbox = self
            .inbox
            .take()
            .ok_or(TransportProcessError::MissingState)?;
        let (owner, exchange) = OfflineInbox::new(inbox);
        self.inbox_exchange = Some(exchange);
        Ok(owner)
    }

    /// Refuses every change waiting for a frame on the axis that ended, and
    /// keeps the ones for the next block.
    pub(super) fn refuse_ended_axis(&mut self) -> Result<(), TransportProcessError> {
        self.acquire_inbox()?;
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .refuse_timed(
                TransportProcessError::SessionAxisRestarted,
                DeckRefusal::AxisRestarted,
            );
        Ok(())
    }

    pub(crate) fn retire_closing(&mut self) -> Result<(), TransportProcessError> {
        self.acquire_inbox()?;
        let inbox = self
            .inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?;
        retire_abandoned_scopes(inbox, self.abandoned.as_mut());
        inbox.retire_closing();
        Ok(())
    }

    pub(crate) fn return_inbox(&mut self, frames: usize) -> Result<(), TransportProcessError> {
        let Some(exchange) = &mut self.inbox_exchange else {
            return Ok(());
        };
        exchange.remaining_frames = exchange
            .remaining_frames
            .checked_sub(frames)
            .ok_or(TransportProcessError::MissingState)?;
        if exchange.remaining_frames != 0 {
            return Ok(());
        }
        let inbox = self
            .inbox
            .take()
            .ok_or(TransportProcessError::MissingState)?;
        if let Err(inbox) = exchange.to_owner.try_push(inbox) {
            self.inbox = Some(inbox);
            return Err(TransportProcessError::MissingState);
        }
        Ok(())
    }

    pub(super) fn with_abandoned(mut self, abandoned: HeapCons<ScopeId>) -> Self {
        self.abandoned = Some(abandoned);
        self
    }
}

impl SessionInbox for TransportState {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> {
        self.inbox.as_mut()?.scope(id)
    }
}

#[cfg(feature = "offline")]
impl OfflineInbox {
    pub(crate) fn new(inbox: HostInbox) -> (Self, InboxExchange) {
        let (to_processor, from_owner) = HeapRb::new(1).split();
        let (to_owner, from_processor) = HeapRb::new(1).split();
        (
            Self {
                inbox: Some(inbox),
                to_processor,
                from_processor,
            },
            InboxExchange {
                to_owner,
                from_owner,
                remaining_frames: 0,
            },
        )
    }

    pub(crate) fn begin_render(&mut self, frames: usize) -> Result<(), TransportProcessError> {
        let inbox = self
            .inbox
            .take()
            .ok_or(TransportProcessError::MissingState)?;
        if let Err((inbox, _)) = self.to_processor.try_push((inbox, frames)) {
            self.inbox = Some(inbox);
            return Err(TransportProcessError::MissingState);
        }
        Ok(())
    }

    pub(crate) fn confirm_root(
        &mut self,
        start: SessionFrame,
        epoch: SessionEpoch,
    ) -> Result<(), TransportProcessError> {
        self.drain()?;
        prepare_root(self.inbox.as_mut(), start, epoch, Ok(()));
        Ok(())
    }

    pub(crate) fn drain(&mut self) -> Result<(), TransportProcessError> {
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .drain();
        Ok(())
    }

    pub(crate) fn end_render(&mut self) -> Result<(), TransportProcessError> {
        self.inbox = Some(
            self.from_processor
                .try_pop()
                .ok_or(TransportProcessError::MissingState)?,
        );
        Ok(())
    }

    pub(crate) fn retire_closing(&mut self) -> Result<(), TransportProcessError> {
        self.inbox
            .as_mut()
            .ok_or(TransportProcessError::MissingState)?
            .retire_closing();
        Ok(())
    }
}

#[cfg(feature = "offline")]
impl SessionInbox for OfflineInbox {
    fn scope(&mut self, id: ScopeId) -> Option<LevelInbox<'_, DeckProtocol>> {
        self.inbox.as_mut()?.scope(id)
    }
}

#[cfg(feature = "offline")]
impl Drop for OfflineInbox {
    fn drop(&mut self) {
        if let Some(inbox) = self.inbox.take() {
            drop(self.to_processor.try_push((inbox, 0)));
        }
    }
}

/// Returns the inbox after all scoped deck processors finish the entire offline turn.
pub(crate) struct SessionInboxReturnNode;

impl AudioNode for SessionInboxReturnNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _configuration: &EmptyConfig,
        _cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        Ok(Self)
    }

    fn info(&self, _configuration: &EmptyConfig) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("SessionInboxReturn")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::STEREO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

impl AudioNodeProcessor for SessionInboxReturnNode {
    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        _buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let frames = info.frames;
        let output_silent = info
            .in_silence_mask
            .all_channels_silent(ChannelCount::STEREO.get() as usize);
        if let Some(transport) = extra.store.try_get_mut::<TransportState>() {
            if frames > 0 {
                transport.record_output_activity(info, output_silent);
            }
            if let Err(error) = transport.return_inbox(frames) {
                let _ = extra.logger.try_error(error.message());
            }
        }
        ProcessStatus::Bypass
    }
}

#[cfg(test)]
mod activity_tests {
    use kithara_command::{Batch, Port, ScopedConfig, When, scoped_channel};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    #[case::deferred(true)]
    #[case::committed(false)]
    fn an_empty_unfinished_batch_keeps_output_required(#[case] deferred: bool) {
        let (mut sender, mut inbox) =
            scoped_channel::<HostProtocol, DeckProtocol>(ScopedConfig::builder().build());
        sender
            .send(
                if deferred { When::Deferred } else { When::Next },
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            )
            .expect("empty fence");
        sender.publish().expect("publication");
        inbox.drain();
        if !deferred {
            inbox
                .root()
                .next_due(SessionFrame::new(0), 1)
                .expect("due fence")
                .commit();
        }
        assert!(!level_quiescent(&inbox.root(), SessionFrame::new(0)));
    }
}
