use std::num::NonZeroU32;

use firewheel::{
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcessStatus,
    },
};
use kithara_platform::sync::Mutex;
use kithara_render::{bridge::SessionInbox, rt::read_render_context};
use kithara_sampler::{Refusal, SamplerRender};
use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;
use triple_buffer::{Input, Output};

use super::{Applied, Binding, Request, SamplerState};
use crate::session::transport::TransportState;

pub(crate) struct SamplerNode {
    processor: Mutex<Option<Processor>>,
}

impl SamplerNode {
    pub(super) fn new(processor: Processor) -> Self {
        Self {
            processor: Mutex::new(Some(processor)),
        }
    }
}

impl AudioNode for SamplerNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _config: &Self::Configuration,
        _cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        self.processor
            .lock()
            .take()
            .ok_or_else(|| NodeError("resident sampler already transferred".into()))
    }

    fn info(&self, _config: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("ResidentSampler")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::ZERO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

impl AudioNodeProcessor for Processor {
    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let Some(binding) = *self.bindings.read() else {
            return ProcessStatus::ClearAllOutputs;
        };
        let Some(scope) = extra
            .store
            .try_get_mut::<TransportState>()
            .and_then(|state| state.scope(binding.scope))
        else {
            return ProcessStatus::ClearAllOutputs;
        };
        if scope.is_closing() {
            scope.retire();
            return ProcessStatus::ClearAllOutputs;
        }
        let Ok(context) = read_render_context(&extra.store, info) else {
            self.publish.write(None);
            return ProcessStatus::ClearAllOutputs;
        };
        self.render_block(&context, buffers.outputs, binding)
    }
}

pub(super) struct Processor {
    rate: NonZeroU32,
    render: SamplerRender,
    publish: Input<Option<Applied>>,
    requests: Output<Option<Request>>,
    bindings: Output<Option<Binding>>,
    version: u64,
    epoch: Option<SessionEpoch>,
    state: SamplerState,
    serial: u64,
    changed_at: SessionFrame,
}

impl Processor {
    pub(super) fn new(
        rate: NonZeroU32,
        render: SamplerRender,
        publish: Input<Option<Applied>>,
        requests: Output<Option<Request>>,
        bindings: Output<Option<Binding>>,
    ) -> Self {
        Self {
            rate,
            render,
            publish,
            requests,
            bindings,
            version: 0,
            epoch: None,
            state: SamplerState::Running,
            serial: 0,
            changed_at: SessionFrame::default(),
        }
    }

    fn render_block(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        binding: Binding,
    ) -> ProcessStatus {
        let epoch = output.session_epoch();
        let start = output.output_frames().start;
        let previous = self.epoch.replace(epoch);
        let restart = previous.is_some_and(|old| old != epoch);
        let interrupted = binding.version != self.version;
        self.version = binding.version;
        let request = self
            .requests
            .update()
            .then(|| *self.requests.output_buffer())
            .flatten();
        if let Some(request) = request {
            self.serial = request.serial;
        }
        let state = if output.sample_rate() != self.rate {
            SamplerState::Incompatible
        } else if restart || interrupted || binding.interrupted {
            SamplerState::Interrupted
        } else if let Some(request) =
            request.filter(|request| request.epoch == epoch && request.version == binding.version)
        {
            request.state
        } else {
            self.state
        };
        if previous.is_none() || restart || interrupted || request.is_some() || self.state != state
        {
            self.changed_at = start;
        }
        if restart || interrupted || self.state != state {
            let reason = if restart {
                Refusal::Epoch
            } else {
                Refusal::Inactive
            };
            self.render.refuse_pending(start, reason);
            if !matches!(state, SamplerState::Running | SamplerState::Paused) {
                self.render.stop_voices();
            }
        }
        self.state = state;
        let status = if state == SamplerState::Running {
            if self.render.render(output, planes).is_err() {
                self.publish.write(None);
                return ProcessStatus::ClearAllOutputs;
            }
            ProcessStatus::OutputsModified
        } else {
            ProcessStatus::ClearAllOutputs
        };
        self.publish.write(Some(Applied {
            output: output.clone(),
            version: self.version,
            state,
            changed_at: self.changed_at,
            serial: self.serial,
        }));
        status
    }
}
