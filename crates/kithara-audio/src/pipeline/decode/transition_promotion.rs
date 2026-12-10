use kithara_platform::time::Duration;
use kithara_signal::AudioChunkInfo;
use kithara_stream::VariantTransition;

use super::transition::{
    IncomingDecode, OutgoingFrontier, PreparedPromotion, PromotionJoin, PromotionReadiness,
    incoming_origin, promotion_readiness, shares_trim_profile, trim_staged_head,
};
use crate::pipeline::decode::{
    core::ActiveDecode, generation::DecoderGeneration, resume::ResumeCursor,
};

impl ActiveDecode {
    pub(crate) fn commit_prepared_promotion(
        &mut self,
        cursor: &ResumeCursor,
        mut prepared: PreparedPromotion,
    ) -> DecoderGeneration {
        if shares_trim_profile(
            self.active.gapless_profile(),
            prepared.generation.gapless_profile(),
        ) {
            prepared
                .generation
                .align_timeline_gap(self.active.timeline_gap());
        }
        let incoming_profile = prepared.generation.spec();
        if self.promotion_breaks_source_clock(&prepared.generation, cursor) {
            self.discontinuity_revision = self.discontinuity_revision.wrapping_add(1);
        }
        match prepared.join {
            PromotionJoin::HardCut => {
                self.blender.replace_active(incoming_profile);
                kithara_test_macros::probe_event!(
                    gapless_join_completed,
                    variant = prepared.transition.incoming_variant().get(),
                    end_ns = prepared
                        .generation
                        .staged
                        .front()
                        .and_then(|chunk| chunk
                            .meta
                            .source_geometry()
                            .and_then(|span| span.position_at(u64::from(chunk.meta.frames))))
                        .and_then(|end| u64::try_from(end.as_nanos()).ok()),
                );
            }
            PromotionJoin::Blend { .. } => self.blender.commit_join(),
        }
        std::mem::replace(&mut self.active, prepared.generation)
    }

    fn promotion_breaks_source_clock(
        &self,
        incoming: &DecoderGeneration,
        cursor: &ResumeCursor,
    ) -> bool {
        let gapless_mode = self.gapless_mode();
        if self.active.spec() != incoming.spec()
            || !self.active.has_same_source_basis(incoming)
            || self.active.media_origin() != incoming.media_origin()
            || self.active.content_origin(gapless_mode) != incoming.content_origin(gapless_mode)
            || self.active.comparison_origin(gapless_mode)
                != incoming_origin(&self.active, incoming, gapless_mode)
        {
            return true;
        }
        let Some(previous) = cursor.decoded_source(self.discontinuity_revision) else {
            return false;
        };
        let Some(next) = incoming.staged.front() else {
            return false;
        };
        !chunks_join_clock(previous, next.meta, incoming.content_origin(gapless_mode))
    }

    pub(crate) fn outgoing_holdback_needs_pcm(&self) -> bool {
        self.outgoing_holdback_cut().is_some()
    }

    pub(super) fn outgoing_holdback_cut(&self) -> Option<u64> {
        let Some(IncomingDecode::Priming {
            frontier,
            generation,
            ..
        }) = self.incoming.as_ref()
        else {
            return None;
        };
        let gapless_mode = self.gapless_mode();
        let target = self.incoming_preparation(*frontier)?;
        let incoming_origin = incoming_origin(&self.active, generation, gapless_mode)?;
        match promotion_readiness(
            &self.active,
            &self.blender,
            generation,
            target,
            incoming_origin,
        ) {
            PromotionReadiness::AwaitingOutgoingPcm { first } => Some(first),
            _ => None,
        }
    }

    /// A finished incoming may trim to an empty tail: the end-of-track hard cut proves nothing
    /// exists past the cut, and an empty tail is exactly consistent with that proof.
    pub(crate) fn prepare_promotion(&mut self) -> Option<PreparedPromotion> {
        let (transition, span, incoming_end) = {
            let IncomingDecode::Priming {
                transition,
                generation,
                frontier,
                ..
            } = self.incoming.as_ref()?
            else {
                return None;
            };
            let gapless_mode = self.gapless_mode();
            let target = self.incoming_preparation(*frontier)?;
            let incoming_origin = incoming_origin(&self.active, generation, gapless_mode)?;
            let PromotionReadiness::Ready(span) = promotion_readiness(
                &self.active,
                &self.blender,
                generation,
                target,
                incoming_origin,
            ) else {
                return None;
            };
            let last = generation.staged.back()?.meta;
            let incoming_end = last.source_span.map_or_else(
                || crate::SourceEnd::new(last.frame_range().end, last.spec.sample_rate),
                |span| {
                    crate::SourceEnd::new(span.end(), span.sample_rate())
                        .with_mapping_revision(span.mapping_revision())
                },
            );
            (*transition, span, incoming_end)
        };
        let IncomingDecode::Priming {
            mut generation,
            preparation,
            ..
        } = self.incoming.take()?
        else {
            return None;
        };
        let trimmed = match trim_staged_head(&mut generation, span.overlap) {
            Ok(trimmed) => trimmed,
            Err(error) => {
                tracing::warn!(?error, "incoming promotion mapping failed");
                self.incoming = Some(IncomingDecode::Failed {
                    transition,
                    generation,
                });
                return None;
            }
        };
        assert!(
            trimmed || generation.is_finished(),
            "BUG: a minted incoming promotion no longer covers its proven cut"
        );
        if let PromotionJoin::Blend {
            frames,
            outgoing_first,
            spec,
        } = span.join
        {
            let active = &self.active;
            let copied = self.blender.prepare_join(|outgoing| {
                active.copy_staged_frames(spec, outgoing_first, frames, outgoing)
            });
            assert!(
                copied,
                "BUG: a minted incoming promotion lost its proven outgoing PCM"
            );
        }
        let resume_head = generation.staged.front().map_or(incoming_end, |first| {
            first.meta.source_span.map_or_else(
                || crate::SourceEnd::new(first.meta.frame_offset, first.meta.spec.sample_rate),
                |span| {
                    crate::SourceEnd::new(span.start(), span.sample_rate())
                        .with_mapping_revision(span.mapping_revision())
                },
            )
        });
        Some(PreparedPromotion {
            generation,
            resume_head,
            transition,
            join: span.join,
            preparation,
        })
    }

    pub(crate) fn restore_prepared_promotion(&mut self, prepared: PreparedPromotion) {
        self.incoming = Some(IncomingDecode::Priming {
            transition: prepared.transition,
            generation: prepared.generation,
            frontier: OutgoingFrontier::Awaiting,
            preparation: prepared.preparation,
        });
    }

    pub(crate) fn take_failed_incoming(
        &mut self,
    ) -> Option<(VariantTransition, DecoderGeneration)> {
        let incoming = self.incoming.take()?;
        match incoming {
            IncomingDecode::Failed {
                transition,
                generation,
            } => Some((transition, generation)),
            incoming => {
                self.incoming = Some(incoming);
                None
            }
        }
    }

    pub(crate) fn transition_holds_output(&self) -> bool {
        if self.active.is_finished() || !self.blender.is_steady() {
            return false;
        }
        let Some(IncomingDecode::Priming {
            frontier,
            generation,
            ..
        }) = self.incoming.as_ref()
        else {
            return false;
        };
        if *frontier == OutgoingFrontier::Awaiting {
            return false;
        }
        let gapless_mode = self.gapless_mode();
        let Some((target, incoming_origin)) = self
            .incoming_preparation(*frontier)
            .zip(incoming_origin(&self.active, generation, gapless_mode))
        else {
            return false;
        };
        !matches!(
            promotion_readiness(
                &self.active,
                &self.blender,
                generation,
                target,
                incoming_origin,
            ),
            PromotionReadiness::AwaitingOutgoingFrontier
        )
    }
}

fn chunks_join_clock(
    previous: AudioChunkInfo,
    next: AudioChunkInfo,
    next_media_origin: Option<Duration>,
) -> bool {
    if previous.spec != next.spec
        || previous.frame_range().end != next.frame_offset
        || previous.media_origin != next_media_origin
    {
        return false;
    }
    previous
        .source_geometry()
        .zip(next.source_geometry())
        .and_then(|(previous, next)| previous.followed_by(next))
        .is_some()
}

pub(crate) mod preparation {
    use kithara_decode::{
        DecodeResult, DecoderChunkOutcome, DecoderSeekOutcome, GaplessMode, GaplessProfile,
        InputState, PrepareWait,
    };
    use kithara_platform::sync::mpsc;
    use kithara_signal::AudioSpec;
    use kithara_stream::{OutgoingDisposition, PendingReason};

    use super::super::transition::{
        IncomingPrime, OutgoingFrontier, PromotionReadiness, classify_incoming_preparation,
        incoming_origin_from, incoming_readiness,
    };
    use crate::{
        consts,
        pipeline::{decode::DecoderGeneration, seek::skip::apply as apply_skip},
    };

    #[cfg(not(target_arch = "wasm32"))]
    mod platform {
        use kithara_decode::{DecodeError, DecodeResult};
        pub(crate) use kithara_platform::tokio::sync::mpsc as requests;
        use kithara_platform::tokio::{runtime::Handle, select, task::spawn_blocking_on};
        use kithara_stream::ReaderControl;

        use super::{
            DecoderGeneration, IncomingPreparationRequest, IncomingPrime, PrepareWait,
            PreparedIncoming,
        };

        pub(super) fn submit(
            requests: &requests::Sender<IncomingPreparationRequest>,
            request: IncomingPreparationRequest,
        ) -> Option<DecoderGeneration> {
            requests
                .try_send(request)
                .err()
                .map(|error| error.into_inner().generation)
        }

        impl IncomingPreparationRequest {
            pub(crate) fn is_abandoned(requested: &mut requests::Receiver<Self>) -> bool {
                match requested.try_recv() {
                    Err(requests::error::TryRecvError::Empty) => false,
                    Err(requests::error::TryRecvError::Disconnected) => true,
                    Ok(_) => unreachable!("incoming preparation owns the only generation"),
                }
            }

            pub(crate) async fn prepare_on(
                mut self,
                runtime: &Handle,
                control: &ReaderControl,
                requested: &mut requests::Receiver<Self>,
            ) -> Option<DecodeResult<PreparedIncoming>> {
                let wait = if control.is_blocking() {
                    PrepareWait::Poll
                } else {
                    PrepareWait::Wait
                };
                loop {
                    if Self::is_abandoned(requested) {
                        return None;
                    }
                    let target = self.target;
                    let prepared =
                        match spawn_blocking_on(runtime, move || self.prepare(wait)).await {
                            Ok(prepared) => prepared,
                            Err(error) => return Some(Err(DecodeError::backend(error))),
                        };
                    if !matches!(prepared.outcome, Ok(IncomingPrime::WaitingForInput)) {
                        return Some(Ok(prepared));
                    }
                    select! {
                        biased;
                        request = requested.recv() => {
                            assert!(request.is_none(), "incoming preparation owns the only generation");
                            return None;
                        }
                        () = control.wait_for_progress() => {}
                    }
                    self = Self {
                        generation: prepared.generation,
                        target,
                    };
                }
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    mod platform {
        pub(crate) use kithara_platform::sync::mpsc as requests;

        use super::{DecoderGeneration, IncomingPreparationRequest};

        pub(super) fn submit(
            requests: &requests::Sender<IncomingPreparationRequest>,
            request: IncomingPreparationRequest,
        ) -> Option<DecoderGeneration> {
            requests.send(request).err().map(|error| error.0.generation)
        }
    }

    pub(crate) use platform::requests;

    pub(crate) struct IncomingPreparationOwner {
        pub(crate) requests: requests::Sender<IncomingPreparationRequest>,
        pub(crate) completion: mpsc::Receiver<DecodeResult<PreparedIncoming>>,
    }

    impl IncomingPreparationOwner {
        /// Returns a rejected generation for retirement by its owner.
        pub(crate) fn submit(
            &self,
            request: IncomingPreparationRequest,
        ) -> Option<DecoderGeneration> {
            platform::submit(&self.requests, request)
        }
    }

    pub(crate) struct IncomingPreparationRequest {
        pub(crate) generation: DecoderGeneration,
        pub(crate) target: IncomingPreparation,
    }

    pub(crate) struct PreparedIncoming {
        pub(crate) generation: DecoderGeneration,
        pub(crate) outcome: DecodeResult<IncomingPrime>,
    }

    impl IncomingPreparationRequest {
        pub(crate) fn prepare(mut self, wait: PrepareWait) -> PreparedIncoming {
            let outcome = self.generation.prepare_incoming(self.target, wait);
            PreparedIncoming {
                outcome,
                generation: self.generation,
            }
        }
    }

    #[derive(Clone, Copy)]
    pub(crate) struct IncomingPreparation {
        pub(in crate::pipeline::decode) frontier: OutgoingFrontier,
        pub(in crate::pipeline::decode) outgoing_spec: AudioSpec,
        pub(in crate::pipeline::decode) outgoing_profile: GaplessProfile,
        pub(in crate::pipeline::decode) outgoing_gap: u64,
        pub(in crate::pipeline::decode) outgoing_origin: u64,
        pub(in crate::pipeline::decode) outgoing_exhausted: bool,
        pub(in crate::pipeline::decode) outgoing_disposition: OutgoingDisposition,
        pub(in crate::pipeline::decode) join_frames: u64,
        pub(in crate::pipeline::decode) gapless_mode: GaplessMode,
    }

    impl IncomingPreparation {
        fn readiness(&self, generation: &DecoderGeneration) -> Option<PromotionReadiness> {
            let origin = incoming_origin_from(
                self.outgoing_profile,
                self.outgoing_gap,
                generation,
                self.gapless_mode,
            )?;
            Some(incoming_readiness(generation, *self, origin))
        }

        fn stage_chunk(
            generation: &mut DecoderGeneration,
            chunk: kithara_signal::AudioChunk,
        ) -> DecodeResult<IncomingPrime> {
            match apply_skip(chunk, generation.pending_head_skip_mut()) {
                Ok(Some(chunk)) if !chunk.samples.is_empty() => generation.stage(chunk)?,
                Ok(Some(_)) | Ok(None) => {}
                Err(error) => {
                    tracing::warn!(?error, "incoming source mapping failed");
                    return Ok(IncomingPrime::Failed);
                }
            }
            Ok(IncomingPrime::Advanced)
        }

        fn input_busy(generation: &DecoderGeneration, wait: PrepareWait) -> bool {
            wait == PrepareWait::Poll && generation.decoder().input_state() == InputState::Busy
        }

        const fn pending_seek_outcome(
            outcome: IncomingPrime,
            input_busy: bool,
        ) -> Option<IncomingPrime> {
            match outcome {
                IncomingPrime::Failed => Some(IncomingPrime::Failed),
                _ if input_busy => Some(IncomingPrime::WaitingForInput),
                IncomingPrime::Advanced => None,
                other => Some(other),
            }
        }

        const fn pending_chunk_outcome(
            reason: PendingReason,
            wait: PrepareWait,
            input_busy: bool,
        ) -> Option<IncomingPrime> {
            match reason {
                PendingReason::VariantChange | PendingReason::SessionRetired => {
                    Some(IncomingPrime::Failed)
                }
                _ if input_busy => Some(IncomingPrime::WaitingForInput),
                PendingReason::Retry => None,
                _ => Some(if matches!(wait, PrepareWait::Poll) {
                    IncomingPrime::Advanced
                } else {
                    IncomingPrime::Pending
                }),
            }
        }

        fn prepare_step(
            &self,
            generation: &mut DecoderGeneration,
            wait: PrepareWait,
        ) -> DecodeResult<Option<IncomingPrime>> {
            let Some(readiness) = self.readiness(generation) else {
                return Ok(Some(IncomingPrime::Failed));
            };
            match readiness {
                PromotionReadiness::Ready(_) => return Ok(Some(IncomingPrime::Ready)),
                PromotionReadiness::AwaitingOutgoingFrontier
                | PromotionReadiness::AwaitingOutgoingPcm { .. } => {
                    return Ok(Some(IncomingPrime::Pending));
                }
                PromotionReadiness::NeedIncoming => {}
            }
            let preparation = generation.prepare_deferred_with_wait(true, self.gapless_mode, wait);
            if let Some(outcome) = classify_incoming_preparation(&preparation) {
                let seek_pending = matches!(preparation, Ok(Some(DecoderSeekOutcome::Pending(_))));
                return Ok(Self::pending_seek_outcome(
                    outcome,
                    seek_pending && Self::input_busy(generation, wait),
                ));
            }
            match generation.next_chunk() {
                Ok(DecoderChunkOutcome::Advanced) => Ok(None),
                Ok(DecoderChunkOutcome::Chunk(chunk)) => {
                    if Self::stage_chunk(generation, *chunk)? == IncomingPrime::Failed {
                        Ok(Some(IncomingPrime::Failed))
                    } else {
                        Ok(None)
                    }
                }
                Err(_) => Ok(Some(IncomingPrime::Failed)),
                Ok(DecoderChunkOutcome::Pending(reason)) => Ok(Self::pending_chunk_outcome(
                    reason,
                    wait,
                    Self::input_busy(generation, wait),
                )),
                Ok(DecoderChunkOutcome::Eof) => {
                    generation.finish_staging()?;
                    Ok(Some(IncomingPrime::Pending))
                }
            }
        }

        pub(in crate::pipeline::decode) fn prepare(
            &self,
            generation: &mut DecoderGeneration,
            wait: PrepareWait,
        ) -> DecodeResult<IncomingPrime> {
            for _ in 0..consts::PRIME_STEPS_PER_PASS {
                if let Some(outcome) = self.prepare_step(generation, wait)? {
                    return Ok(outcome);
                }
            }
            Ok(IncomingPrime::Advanced)
        }
    }

    #[cfg(test)]
    pub(crate) mod fixtures {
        use kithara_stream::VariantTransition;

        use crate::pipeline::decode::{DecoderGeneration, core::ActiveDecode};

        #[cfg(not(target_arch = "wasm32"))]
        mod platform {
            use kithara_decode::{DecodeError, PrepareWait};
            use kithara_platform::{
                sync::mpsc,
                tokio::task::{spawn, spawn_blocking},
            };

            use super::super::{IncomingPreparationOwner, IncomingPreparationRequest, requests};

            pub(crate) fn preparation_owner() -> IncomingPreparationOwner {
                let (requests, mut requested) = requests::channel::<IncomingPreparationRequest>(1);
                let (completed, completion) = mpsc::channel();
                drop(spawn(async move {
                    while let Some(request) = requested.recv().await {
                        let result = spawn_blocking(move || request.prepare(PrepareWait::Wait))
                            .await
                            .map_err(DecodeError::backend);
                        if completed.send(result).is_err() {
                            return;
                        }
                    }
                }));
                IncomingPreparationOwner {
                    requests,
                    completion,
                }
            }
        }

        #[cfg(target_arch = "wasm32")]
        mod platform {
            use kithara_decode::PrepareWait;
            use kithara_platform::{sync::mpsc, thread};

            use super::super::{IncomingPreparationOwner, IncomingPreparationRequest, requests};

            pub(crate) fn preparation_owner() -> IncomingPreparationOwner {
                let (requests, requested) = requests::channel::<IncomingPreparationRequest>();
                let (completed, completion) = mpsc::channel();
                drop(thread::spawn(move || {
                    while let Ok(request) = requested.recv() {
                        if completed
                            .send(Ok(request.prepare(PrepareWait::Wait)))
                            .is_err()
                        {
                            return;
                        }
                    }
                }));
                IncomingPreparationOwner {
                    requests,
                    completion,
                }
            }
        }

        pub(crate) use platform::preparation_owner;

        pub(crate) fn install(
            decode: &mut ActiveDecode,
            transition: VariantTransition,
            generation: DecoderGeneration,
        ) -> Option<DecoderGeneration> {
            if decode.incoming_is_preparing(transition) {
                assert!(decode.begin_incoming_build(transition, preparation_owner()));
            }
            decode.install_incoming(transition, generation)
        }
    }
}
