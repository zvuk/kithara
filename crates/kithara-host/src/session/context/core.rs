use std::{num::NonZeroU32, ops::Deref};

use firewheel::{
    ActivateInfo, FirewheelConfig, FirewheelContext,
    error::CompileGraphError,
    graph::{Edge, EdgeID, PortIdx},
    node::{AudioNode, NodeID, ProcStore},
};
use kithara_platform::sync::Arc;
use kithara_play::{FxRackSnapshot, FxSlotRefusal};
use kithara_render::rt::{StreamShape, converge_fx_slots};
use ringbuf::{
    HeapProd, HeapRb,
    traits::{Producer, Split},
};
use smallvec::SmallVec;

use super::{GraphError, credits::Credits};
use crate::session::processor::SessionProcessor;

pub(crate) type FxActivationInit =
    Box<dyn Fn(NonZeroU32) -> Result<FxRackSnapshot, FxSlotRefusal> + Send>;

pub(crate) type OutputReadiness = Arc<dyn Fn() -> bool + Send + Sync>;

/// Owns every writer of the Host's framework queue, reserving before graph mutation.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct SessionGraph {
    pub(super) inner: Option<FirewheelContext>,
    credits: Credits,
    reserved: bool,
    pub(super) stop: Option<HeapProd<()>>,
    #[field(get, vis = "pub(crate)")]
    pub(super) output_starting: bool,
    pub(crate) readiness: Option<OutputReadiness>,
    fx_on_first_activate: Option<FxActivationInit>,
    activated_fx_snapshot: Option<FxRackSnapshot>,
    #[cfg(target_arch = "wasm32")]
    pub(super) clock: Option<crate::session::web_output::WebClock>,
}

impl SessionGraph {
    pub(crate) fn new(config: FirewheelConfig) -> Self {
        Self {
            credits: Credits::new(config.channel_capacity),
            inner: Some(FirewheelContext::new(config)),
            reserved: false,
            stop: None,
            output_starting: false,
            readiness: None,
            fx_on_first_activate: None,
            activated_fx_snapshot: None,
            #[cfg(target_arch = "wasm32")]
            clock: None,
        }
    }

    pub(crate) fn set_fx_on_first_activate(&mut self, init: FxActivationInit) {
        self.fx_on_first_activate = Some(init);
    }

    pub(crate) fn take_activated_fx_snapshot(&mut self) -> Option<FxRackSnapshot> {
        self.activated_fx_snapshot.take()
    }

    /// Settles returned SDK schedule storage before activation at the admitted geometry.
    pub(crate) fn activate(&mut self, info: ActivateInfo) -> Result<SessionProcessor, GraphError> {
        if !self.is_active() {
            self.inner
                .as_mut()
                .expect("context is owned until drop")
                .update()?;
        }
        self.reserve()?;
        if let Some(init) = self.fx_on_first_activate.as_ref() {
            let settled = init(info.sample_rate)?;
            if let Some(store) = self.proc_store_mut() {
                let _ = converge_fx_slots(store, &settled);
            }
            self.activated_fx_snapshot = Some(settled);
        }
        let processor = self
            .inner
            .as_mut()
            .expect("context is owned until drop")
            .activate(info)?;
        self.fx_on_first_activate = None;
        self.credits.sent(self.heartbeat());
        self.reserved = false;
        let (stop, stopped) = HeapRb::new(1).split();
        self.stop = Some(stop);
        Ok(SessionProcessor::new(
            processor,
            usize::try_from(info.num_stream_out_channels).expect("output channels fit usize"),
            stopped,
        ))
    }

    pub(crate) fn add_node<T: AudioNode + 'static>(
        &mut self,
        node: T,
        config: Option<T::Configuration>,
    ) -> Result<NodeID, GraphError> {
        self.reserve()?;
        self.inner
            .as_mut()
            .expect("context is owned until drop")
            .add_node(node, config)
            .map_err(GraphError::Node)
    }

    pub(crate) fn connect(
        &mut self,
        source: NodeID,
        destination: NodeID,
        ports: &[(PortIdx, PortIdx)],
        cycles: bool,
    ) -> Result<SmallVec<[EdgeID; 4]>, GraphError> {
        self.reserve()?;
        self.inner
            .as_mut()
            .expect("context is owned until drop")
            .connect(source, destination, ports, cycles)
            .map_err(GraphError::from)
    }

    pub(crate) fn has_session_clock(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        if let Some(clock) = &self.clock {
            if self.output_starting {
                return clock.initial();
            }
        }
        self.stream_info().is_some()
    }

    pub(crate) fn negotiated_shape(&self) -> Option<StreamShape> {
        #[cfg(target_arch = "wasm32")]
        if let Some(clock) = &self.clock {
            let info = clock.info();
            return Some(StreamShape::new(info.max_block_frames, info.sample_rate));
        }
        self.stream_info()
            .map(|info| StreamShape::new(info.max_block_frames, info.sample_rate))
    }

    fn observe(&mut self) {
        if self.is_active() {
            self.credits.observe(self.heartbeat());
        } else {
            self.credits.returned();
        }
    }

    pub(crate) fn quiescent(&mut self) -> bool {
        self.observe();
        !self.reserved && self.credits.empty()
    }

    pub(crate) fn remove_node(&mut self, node: NodeID) -> Result<SmallVec<[Edge; 4]>, GraphError> {
        self.reserve()?;
        self.inner
            .as_mut()
            .expect("context is owned until drop")
            .remove_node(node)
            .map_err(GraphError::from)
    }

    pub(crate) fn request_deactivate(&mut self) {
        if let Some(stop) = &mut self.stop {
            let _ = stop.try_push(());
        }
    }

    pub(crate) const fn restore_reservation(&mut self, reserved: bool) {
        self.reserved = reserved;
    }

    pub(crate) fn reserve(&mut self) -> Result<bool, GraphError> {
        self.observe();
        let prior = self.reserved;
        if !prior && !self.credits.available() {
            return Err(GraphError::Full);
        }
        self.reserved = true;
        Ok(prior)
    }

    /// Compiles reserved structural edits; Host settings use their scoped command channel.
    pub(crate) fn update(&mut self) -> Result<(), GraphError> {
        #[cfg(target_arch = "wasm32")]
        if let Some(clock) = &mut self.clock {
            clock.publish().map_err(GraphError::Device)?;
        }
        self.inner
            .as_mut()
            .expect("context is owned until drop")
            .update()?;
        if self.reserved && self.is_active() {
            self.credits.sent(self.heartbeat());
            self.reserved = false;
        }
        Ok(())
    }

    delegate::delegate! {
        to self.inner.as_mut().expect("context is owned until drop") {
            pub(crate) fn cycle_detected(&mut self) -> Result<(), CompileGraphError>;
            pub(crate) fn proc_store_mut(&mut self) -> Option<&mut ProcStore>;
        }
    }
}

impl Deref for SessionGraph {
    type Target = FirewheelContext;

    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().expect("context is owned until drop")
    }
}
