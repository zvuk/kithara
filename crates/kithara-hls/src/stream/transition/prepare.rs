use std::io::{Error as IoError, ErrorKind};

use kithara_abr::{PendingAbrClaim, VariantIndex};
use kithara_bufpool::HasPool;
use kithara_platform::{sync::Arc, time::Duration};
use kithara_stream::{
    ConstructionGate, MediaInfo, OpenedVariantReader, ReaderProfile, SourceError, StreamError,
    StreamResult, VariantReaderPlan, VariantTransition,
};

use super::{
    super::coord::HlsCoord,
    slots::{IncomingSlot, transition_for_claim, unsupported_pending_claim},
};
use crate::stream::session::{HlsSession, HlsSessionReader};

impl<S> HlsCoord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Retires the outgoing look-ahead before returning, since it holds the downloader capacity
    /// this slot's construction needs and its bytes lie past the transition's cut.
    pub(in crate::stream) fn prepare_planned_variant_reader(
        &self,
        plan: VariantReaderPlan,
        profile: ReaderProfile,
    ) -> StreamResult<Option<VariantTransition>> {
        let mut state = self.sessions.transition.lock();
        let transition = plan.transition();
        let claim = match self.abr.pending_claim() {
            PendingAbrClaim::Absent => {
                let discarded = self.discard_incoming(&mut state, true);
                drop(state);
                if discarded {
                    self.reopen_parked_peer();
                }
                return Ok(None);
            }
            PendingAbrClaim::Locked(claim) => {
                if let Some(slot) = state.incoming.as_ref()
                    && slot.claim == claim
                {
                    if slot.transition != transition {
                        return Ok(None);
                    }
                    let active_matches = self.variant_index() == transition.active_variant().get();
                    if !active_matches {
                        let discarded = self.discard_incoming(&mut state, false);
                        drop(state);
                        if discarded {
                            self.reopen_parked_peer();
                        }
                        return Ok(None);
                    }
                    validate_hls_reader_plan(&plan, &slot.session.media_info(), slot.landing_time)?;
                    if slot.profile != profile {
                        return Err(StreamError::Source(SourceError::Io(IoError::new(
                            ErrorKind::InvalidInput,
                            "reader profile changed within one variant transition",
                        ))));
                    }
                    return Ok(Some(slot.transition));
                }
                let discarded = self.discard_incoming(&mut state, true);
                drop(state);
                if discarded {
                    self.reopen_parked_peer();
                }
                return Ok(None);
            }
            PendingAbrClaim::Ready(claim) => claim,
            _ => return Err(unsupported_pending_claim()),
        };
        let expected = transition_for_claim(claim, VariantIndex::new(self.variant_index()));
        if transition != expected {
            let abort_intent = state
                .incoming
                .as_ref()
                .filter(|slot| slot.transition == transition)
                .map(|slot| slot.claim != claim);
            let discarded = abort_intent
                .is_some_and(|abort_intent| self.discard_incoming(&mut state, abort_intent));
            drop(state);
            if discarded {
                self.reopen_parked_peer();
            }
            return Ok(None);
        }

        if let Some(slot) = state.incoming.as_ref()
            && slot.transition == transition
        {
            validate_hls_reader_plan(&plan, &slot.session.media_info(), slot.landing_time)?;
            if slot.profile != profile {
                return Err(StreamError::Source(SourceError::Io(IoError::new(
                    ErrorKind::InvalidInput,
                    "reader profile changed within one variant transition",
                ))));
            }
            return Ok(Some(transition));
        }
        let discarded = self.discard_other_incoming(&mut state, claim);
        let outgoing = self.active_session();
        let result = (|| {
            let target = Arc::clone(self.incoming_target(transition, claim)?);
            let landing_time = plan.landing_time();
            validate_hls_reader_plan(&plan, &target.media_info(), landing_time)?;
            let session = match HlsSession::incoming(
                self.cancel.child(),
                profile,
                self.signal(),
                transition,
                target,
                landing_time,
            ) {
                Ok(session) => Arc::new(session),
                Err(error) => {
                    let _ = self.abr_state.abort_pending(claim.ticket());
                    return Err(error);
                }
            };
            if !self.claim_still_current(claim, transition) {
                session.abort();
                let _ = self.abr_state.abort_pending(claim.ticket());
                return Ok(None);
            }

            let reader = HlsSessionReader::open(
                Arc::clone(&session),
                session.new_reader_control(),
                Some(ConstructionGate::default()),
                Arc::clone(&self.emit),
            );
            let reader = OpenedVariantReader::new(plan, reader);
            self.sessions.publish_exact_two(
                &mut state,
                Arc::clone(&outgoing),
                Arc::clone(&session),
            );
            state.incoming = Some(IncomingSlot {
                claim,
                landing_time,
                profile,
                session,
                transition,
                reader: Some(reader),
            });
            Ok(Some(transition))
        })();
        drop(state);
        let prepared = matches!(&result, Ok(Some(_)));
        if prepared {
            self.retire_outgoing_lookahead(&outgoing);
        }
        if discarded || prepared {
            self.reopen_parked_peer();
        }
        result
    }
}

fn validate_hls_reader_plan(
    plan: &VariantReaderPlan,
    media_info: &MediaInfo,
    landing_time: Duration,
) -> StreamResult<()> {
    if plan.media_info() == media_info && plan.landing_time() == landing_time {
        return Ok(());
    }
    Err(StreamError::Source(SourceError::Io(IoError::new(
        ErrorKind::InvalidInput,
        "reader plan does not match the exact incoming variant",
    ))))
}
