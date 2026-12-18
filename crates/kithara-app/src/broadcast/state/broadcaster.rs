use std::mem;

use kithara::platform::{
    time::{Duration, Instant},
    tokio::task,
};

use super::{BroadcastTelemetry, Packager};
use crate::{broadcast::BroadcastBindMode, master_outputs::MasterOutputsHandle, pools::AppHost};

pub(crate) struct Broadcaster<P: Packager> {
    pub(super) phase: Phase<P>,
    bind_mode: BroadcastBindMode,
    config: P::Config,
    last_error: Option<String>,
    restart_after_stop: bool,
}

pub(super) enum Phase<P: Packager> {
    Off,
    Requested,
    Running { live: P::Live },
    Stopping,
}

/// A stream handed over for shutdown; the drain runs off the frame loop.
pub(crate) struct BroadcastStop<P: Packager>(pub(super) P::Live);

impl<P: Packager> Broadcaster<P> {
    pub(crate) const fn new(config: P::Config) -> Self {
        Self {
            bind_mode: BroadcastBindMode::Loopback,
            config,
            last_error: None,
            phase: Phase::Off,
            restart_after_stop: false,
        }
    }

    pub(crate) fn bind_mode(&self) -> BroadcastBindMode {
        self.bind_mode
    }

    pub(crate) fn complete_stop(&mut self) {
        if matches!(self.phase, Phase::Stopping) {
            self.phase = if mem::take(&mut self.restart_after_stop) {
                Phase::Requested
            } else {
                Phase::Off
            };
        }
    }

    pub(crate) const fn is_available() -> bool {
        P::IS_AVAILABLE
    }

    /// Serving. A pending request and a draining stop are both off air.
    pub(crate) const fn is_on_air(&self) -> bool {
        matches!(self.phase, Phase::Running { .. })
    }

    pub(crate) const fn is_pending(&self) -> bool {
        matches!(self.phase, Phase::Requested | Phase::Stopping)
    }

    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) fn poll(&mut self, host: &AppHost, master: &mut MasterOutputsHandle) {
        if let Phase::Running { live } = &self.phase {
            let is_live = P::is_live(live);
            self.last_error = P::telemetry(live).last_error;
            if !is_live {
                if let Err(error) = P::release(master) {
                    tracing::error!(%error, "failed to release stopped broadcast output group");
                }
                self.phase = Phase::Off;
            }
            return;
        }
        if !matches!(self.phase, Phase::Requested) {
            return;
        }
        match P::start(host, master, &self.config, self.bind_mode) {
            Ok(Some(live)) => {
                tracing::info!(url = P::url(&live), "broadcast is live");
                self.last_error = None;
                self.phase = Phase::Running { live };
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "broadcast did not start");
                self.last_error = Some(error.to_string());
                self.phase = Phase::Off;
            }
        }
    }

    pub(crate) fn release(&mut self, master: &mut MasterOutputsHandle) {
        if matches!(self.phase, Phase::Running { .. })
            && let Err(error) = P::release(master)
        {
            tracing::error!(%error, "failed to release broadcast output group during shutdown");
        }
    }

    pub(crate) fn set_bind_mode(
        &mut self,
        master: &mut MasterOutputsHandle,
        mode: BroadcastBindMode,
    ) -> Option<BroadcastStop<P>> {
        if self.bind_mode == mode {
            return None;
        }
        self.bind_mode = mode;
        match mem::replace(&mut self.phase, Phase::Off) {
            Phase::Running { live } => {
                self.restart_after_stop = true;
                Some(self.stop(master, live))
            }
            other => {
                self.phase = other;
                None
            }
        }
    }

    pub(crate) fn shut_down(
        &mut self,
        master: &mut MasterOutputsHandle,
    ) -> Option<BroadcastStop<P>> {
        self.restart_after_stop = false;
        match mem::replace(&mut self.phase, Phase::Off) {
            Phase::Off | Phase::Requested => None,
            Phase::Running { live } => Some(self.stop(master, live)),
            Phase::Stopping => {
                self.phase = Phase::Stopping;
                None
            }
        }
    }

    fn stop(&mut self, master: &mut MasterOutputsHandle, live: P::Live) -> BroadcastStop<P> {
        if let Err(error) = P::release(master) {
            tracing::error!(%error, "failed to release broadcast output group");
        }
        self.phase = Phase::Stopping;
        BroadcastStop(live)
    }

    pub(crate) fn telemetry(&self) -> BroadcastTelemetry {
        match &self.phase {
            Phase::Running { live } => P::telemetry(live),
            Phase::Off | Phase::Requested | Phase::Stopping => BroadcastTelemetry {
                last_error: self.last_error.clone(),
                ..BroadcastTelemetry::default()
            },
        }
    }

    pub(crate) fn toggle(&mut self, master: &mut MasterOutputsHandle) -> Option<BroadcastStop<P>> {
        self.restart_after_stop = false;
        match mem::replace(&mut self.phase, Phase::Off) {
            Phase::Off => {
                self.last_error = None;
                self.phase = Phase::Requested;
            }
            Phase::Requested => {}
            Phase::Running { live } => return Some(self.stop(master, live)),
            Phase::Stopping => self.phase = Phase::Stopping,
        }
        None
    }

    pub(crate) fn url(&self) -> Option<&str> {
        match &self.phase {
            Phase::Running { live } => Some(P::url(live)),
            Phase::Off | Phase::Requested | Phase::Stopping => None,
        }
    }
}

impl<P: Packager> BroadcastStop<P> {
    pub(crate) fn drain(self) -> Duration {
        let started = Instant::now();
        P::stop(self.0);
        started.elapsed()
    }

    pub(crate) async fn run(self) -> Option<Duration> {
        match task::spawn_blocking(move || self.drain()).await {
            Ok(duration) => Some(duration),
            Err(error) => {
                tracing::error!(%error, "broadcast stop worker failed");
                None
            }
        }
    }
}
