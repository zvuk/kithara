use std::num::NonZeroU32;

use firewheel::{
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcessStatus,
    },
};
use kithara_bufpool::SampleBuffer;
use kithara_platform::sync::Mutex;
use kithara_render::{bridge::SessionInbox, rt::read_render_context};
use kithara_sampler::{Refusal, SamplerRender};
use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;
use triple_buffer::{Input, Output};

use super::registration::{Applied, Binding, Request, SamplerState};
use crate::{consts::STEREO_CHANNELS, session::transport::TransportState};

pub(crate) struct SamplerNode {
    processor: Mutex<Option<Processor>>,
    buses: usize,
}

impl SamplerNode {
    pub(super) fn new(buses: usize, processor: Processor) -> Self {
        Self {
            processor: Mutex::new(Some(processor)),
            buses,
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
        let channels = u32::try_from(self.buses.saturating_mul(STEREO_CHANNELS))
            .ok()
            .and_then(ChannelCount::new)
            .ok_or_else(|| NodeError("sampler output channels exceed graph limit".into()))?;
        Ok(AudioNodeInfo::new()
            .debug_name("ResidentSampler")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::ZERO,
                num_outputs: channels,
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
    max_block_frames: usize,
    render: SamplerRender,
    bus_planes: Box<[SampleBuffer]>,
    publish: Input<Option<Applied>>,
    requests: Output<Option<Request>>,
    bindings: Output<Option<Binding>>,
    version: u64,
    epoch: Option<SessionEpoch>,
    state: SamplerState,
    serial: u64,
    changed_at: SessionFrame,
    processed_blocks: u64,
}

impl Processor {
    pub(super) fn new(
        rate: NonZeroU32,
        max_block_frames: usize,
        render: SamplerRender,
        bus_planes: Box<[SampleBuffer]>,
        publish: Input<Option<Applied>>,
        requests: Output<Option<Request>>,
        bindings: Output<Option<Binding>>,
    ) -> Self {
        Self {
            rate,
            max_block_frames,
            render,
            bus_planes,
            publish,
            requests,
            bindings,
            version: 0,
            epoch: None,
            state: SamplerState::Running,
            serial: 0,
            changed_at: SessionFrame::default(),
            processed_blocks: 0,
        }
    }

    fn applied_state(
        &self,
        output: &OutputContext,
        epoch: SessionEpoch,
        binding: Binding,
        request: Option<Request>,
        restart: bool,
        interrupted: bool,
    ) -> SamplerState {
        if output.sample_rate() != self.rate {
            return SamplerState::Incompatible;
        }
        if restart || interrupted || binding.interrupted {
            return SamplerState::Interrupted;
        }
        request
            .filter(|request| request.epoch == epoch && request.version == binding.version)
            .map_or(self.state, |request| request.state)
    }

    fn fence(&mut self, start: SessionFrame, restart: bool, state: SamplerState) {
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

    fn render_block(
        &mut self,
        output: &OutputContext,
        outputs: &mut [&mut [f32]],
        binding: Binding,
    ) -> ProcessStatus {
        self.processed_blocks = self.processed_blocks.saturating_add(1);
        let Some(frames) = output.frame_count() else {
            self.publish.write(None);
            return ProcessStatus::ClearAllOutputs;
        };
        let buses = self.render.bus_count();
        let required_channels = buses.saturating_mul(STEREO_CHANNELS);
        let epoch = output.session_epoch();
        let start = output.output_frames().start;
        let previous = self.epoch.replace(epoch);
        let restart = previous.is_some_and(|old| old != epoch);
        let interrupted = binding.version != self.version;
        self.version = binding.version;
<<<<<<< HEAD
        let request = self.take_request();
        let state = self.applied_state(output, epoch, binding, request, restart, interrupted);
=======
        let request = self
            .requests
            .update()
            .then(|| *self.requests.output_buffer())
            .flatten();
        if let Some(request) = request {
            self.serial = request.serial;
        }
        let state = if output.sample_rate() != self.rate
            || frames > self.max_block_frames
            || outputs.len() < required_channels
            || self.bus_planes.len() != buses
        {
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
>>>>>>> 3a9ed62bac (feat(sampler,host): route shared voice pool across stereo output buses)
        if previous.is_none() || restart || interrupted || request.is_some() || self.state != state
        {
            self.changed_at = start;
        }
        if restart || interrupted || self.state != state {
            self.fence(start, restart, state);
        }
        self.state = state;
<<<<<<< HEAD
        let Some(status) = self.render_state(output, planes, state) else {
            return ProcessStatus::ClearAllOutputs;
=======
        let status = if state == SamplerState::Running {
            if !self.render_buses(output, outputs, frames, required_channels) {
                self.publish.write(None);
                return ProcessStatus::ClearAllOutputs;
            }
            ProcessStatus::OutputsModified
        } else {
            ProcessStatus::ClearAllOutputs
>>>>>>> 3a9ed62bac (feat(sampler,host): route shared voice pool across stereo output buses)
        };
        self.publish.write(Some(Applied {
            output: output.clone(),
            version: self.version,
            state,
            changed_at: self.changed_at,
            serial: self.serial,
            processed_blocks: self.processed_blocks,
        }));
        status
    }

<<<<<<< HEAD
    fn render_state(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        state: SamplerState,
    ) -> Option<ProcessStatus> {
        if state != SamplerState::Running {
            return Some(ProcessStatus::ClearAllOutputs);
        }
        if self.render.render(output, planes).is_err() {
            self.publish.write(None);
            return None;
        }
        Some(ProcessStatus::OutputsModified)
    }

    fn take_request(&mut self) -> Option<Request> {
        let request = self
            .requests
            .update()
            .then(|| *self.requests.output_buffer())
            .flatten();
        if let Some(request) = request {
            self.serial = request.serial;
        }
        request
=======
    fn render_buses(
        &mut self,
        output: &OutputContext,
        outputs: &mut [&mut [f32]],
        frames: usize,
        required_channels: usize,
    ) -> bool {
        let max_block_frames = self.max_block_frames;
        let Processor {
            render, bus_planes, ..
        } = self;
        let mut planes: [&mut [f32]; firewheel::channel_config::MAX_CHANNELS] =
            std::array::from_fn(|_| &mut [][..]);
        for (bus, storage) in bus_planes.iter_mut().enumerate() {
            let (left, right) =
                storage[..max_block_frames * STEREO_CHANNELS].split_at_mut(max_block_frames);
            planes[bus * STEREO_CHANNELS] = &mut left[..frames];
            planes[bus * STEREO_CHANNELS + 1] = &mut right[..frames];
        }
        if render
            .render_buses(output, &mut planes[..required_channels])
            .is_err()
        {
            return false;
        }
        for (dst, src) in outputs[..required_channels]
            .iter_mut()
            .zip(&planes[..required_channels])
        {
            dst[..frames].copy_from_slice(&src[..frames]);
        }
        true
>>>>>>> 3a9ed62bac (feat(sampler,host): route shared voice pool across stereo output buses)
    }
}
