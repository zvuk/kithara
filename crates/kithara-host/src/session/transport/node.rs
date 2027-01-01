use firewheel::node::{
    AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
    NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcStreamCtx, ProcessStatus,
};
use kithara_command::{ScopeId, ScopedConfig, ScopedSender, scoped_channel};
use kithara_config::Config;
use kithara_render::{
    bridge::{DeckProtocol, FxRackSnapshot},
    rt::{
        install_fx_slots, install_render_context, invalidate_render_context, publish_render_context,
    },
};
use kithara_signal::{OutputContext, SessionFrame};
use kithara_sync::SessionAnchor;
use kithara_test_utils::kithara;
use ringbuf::{HeapProd, HeapRb, traits::Split};
use triple_buffer::{Output, triple_buffer};

use super::{
    commit::{SessionGridGeneration, TransportObservation},
    process::{
        TransportFrame, TransportObservationInput, TransportState, process_transport,
        restart_transport,
    },
};
use crate::{
    rt::{applied_spans, install_applied_spans},
    session::{
        context::SessionGraph,
        cycle::{CycleObservation, CycleRuntime, command::Cutoff},
        queue::HostProtocol,
    },
    settings::HostSettings,
};

type InstalledTransport = (
    ScopedSender<HostProtocol, DeckProtocol>,
    Output<TransportObservation>,
    HeapProd<ScopeId>,
    Output<CycleObservation>,
);

pub(crate) fn install(
    ctx: &mut SessionGraph,
    session_grid: SessionGridGeneration,
    settings: HostSettings,
    config: ScopedConfig,
    cutoff: Output<Cutoff>,
) -> Result<InstalledTransport, &'static str> {
    let initial = TransportObservation::new(None, session_grid);
    let (observation_input, observation_output) = triple_buffer(&initial);
    let (cycle_input, cycle_output) = triple_buffer(&CycleObservation::empty());
    let (channel, inbox) = scoped_channel::<HostProtocol, DeckProtocol>(config);
    let (abandoned_tx, abandoned_rx) =
        HeapRb::<ScopeId>::new(usize::from(config.values().scopes.get())).split();
    let store = ctx
        .proc_store_mut()
        .ok_or("session transport store is unavailable while the stream is running")?;
    let root_capacity = config.values().root.values().capacity.get();
    let capacity = root_capacity.saturating_add(1);
    install_render_context(store, capacity)?;
    install_applied_spans(store, settings, root_capacity)?;
    let mut transport = TransportState::new(
        inbox,
        session_grid,
        CycleRuntime::new(Some(cycle_input), root_capacity),
    );
    transport.abandoned = Some(abandoned_rx);
    transport.cycles.cutoff = Some(cutoff);
    store
        .insert(transport)
        .map_err(|_| "session transport state store slot already exists")?;
    store
        .insert(TransportObservationInput::new(observation_input))
        .map_err(|_| "session transport observation store slot already exists")?;
    ctx.add_node(SessionTransportNode { capacity }, None)
        .map_err(|_| "session transport node was rejected by the audio graph")?;
    Ok((channel, observation_output, abandoned_tx, cycle_output))
}

pub(crate) fn install_fx(
    ctx: &mut SessionGraph,
    fx_values: &FxRackSnapshot,
    config: ScopedConfig,
) -> Result<(), &'static str> {
    let store = ctx
        .proc_store_mut()
        .ok_or("session transport store is unavailable while the stream is running")?;
    install_fx_slots(
        store,
        fx_values,
        config.values().root.values().capacity.get(),
    )
}

pub(crate) struct SessionTransportNode {
    capacity: usize,
}

impl AudioNode for SessionTransportNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _configuration: &Self::Configuration,
        _cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        Ok(SessionTransportProcessor::new(self.capacity))
    }

    fn info(&self, _configuration: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("SessionTransport")
            .is_pre_process())
    }
}

pub(crate) struct SessionTransportProcessor {
    tempos: Vec<SessionAnchor>,
}

impl SessionTransportProcessor {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            tempos: Vec::with_capacity(capacity),
        }
    }
}

impl AudioNodeProcessor for SessionTransportProcessor {
    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        _buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let processed = process_transport(info, &mut extra.store);
        self.tempos.clear();
        let mut complete = true;
        if let Some(spans) = applied_spans(&extra.store, info.frames) {
            for (range, span) in spans {
                if range.is_empty() {
                    continue;
                }
                if let Some(anchor) = span.anchor() {
                    if self.tempos.last() != Some(&anchor) {
                        if self.tempos.len() == self.tempos.capacity() {
                            complete = false;
                            break;
                        }
                        self.tempos.push(anchor);
                    }
                } else {
                    complete = false;
                }
            }
        } else {
            complete = false;
        }
        let context = processed
            .as_ref()
            .ok()
            .filter(|_| complete)
            .and_then(|transport| build(info, transport));
        let invalid = context.is_none();
        let replaced = match context {
            Some(context) => publish_render_context(&mut extra.store, context, &self.tempos),
            None => invalidate_render_context(&mut extra.store),
        };
        if let Err(error) = replaced {
            let _ = extra.logger.try_error(error);
        } else if invalid {
            let message = processed
                .err()
                .map_or("render context is invalid", |error| error.message());
            let _ = extra.logger.try_error(message);
        }
        ProcessStatus::ClearAllOutputs
    }

    fn stream_stopped(&mut self, context: &mut ProcStreamCtx) {
        if invalidate_render_context(context.store).is_err() {
            let _ = context
                .logger
                .try_error("render context store slot is missing");
        }
        if let Err(error) = restart_transport(context.store) {
            let _ = context.logger.try_error(error.message());
        }
    }
}

fn build(info: &ProcInfo, transport: &TransportFrame) -> Option<OutputContext> {
    let output_frames = info.clock_samples_range();
    OutputContext::new(
        SessionFrame::new(output_frames.start.0)..SessionFrame::new(output_frames.end.0),
        info.sample_rate,
        transport.session_epoch,
        Some(transport.transport_revision),
    )
}
