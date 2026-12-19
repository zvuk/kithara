use std::{
    error::Error,
    net::{Ipv4Addr, SocketAddr},
};

use crate::{master_outputs::MasterOutputsHandle, pools::AppHost};

/// Loopback by default; LAN binds every interface on an ephemeral port.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BroadcastBindMode {
    #[default]
    Loopback,
    Lan,
}

impl From<BroadcastBindMode> for SocketAddr {
    fn from(mode: BroadcastBindMode) -> Self {
        match mode {
            BroadcastBindMode::Loopback => Self::from((Ipv4Addr::LOCALHOST, 0)),
            BroadcastBindMode::Lan => Self::from((Ipv4Addr::UNSPECIFIED, 0)),
        }
    }
}

pub(crate) type BroadcastResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Live counters the bar reads while a packager is running.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BroadcastTelemetry {
    pub(crate) segments: u64,
    pub(crate) dropped_samples: u64,
    pub(crate) active_listeners: u32,
    pub(crate) served_requests: u64,
    pub(crate) last_error: Option<String>,
}

/// What the bar needs from a packager. `Live` has no values where the
/// `broadcast` feature is off, which makes the running phase unconstructable.
pub(crate) trait Packager: 'static {
    type Config: Clone + Send + 'static;
    type Live: Send + 'static;

    /// Whether this build carries a packager at all. The UI reads it instead
    /// of gating its own call sites on the feature.
    const IS_AVAILABLE: bool;

    fn is_live(live: &Self::Live) -> bool;

    /// Releases the master broadcast slot before the packager drains.
    fn release(master: &mut MasterOutputsHandle) -> BroadcastResult<()>;

    /// `Ok(None)`: no device rate measured yet, so the request stands.
    fn start(
        host: &AppHost,
        master: &mut MasterOutputsHandle,
        config: &Self::Config,
        bind_mode: BroadcastBindMode,
    ) -> BroadcastResult<Option<Self::Live>>;

    /// Drains the stream and shuts it down. Blocking.
    fn stop(live: Self::Live);

    fn telemetry(_live: &Self::Live) -> BroadcastTelemetry {
        BroadcastTelemetry::default()
    }

    fn url(live: &Self::Live) -> &str;
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use kithara::host::HostConfig;

    use super::{
        super::{
            absent::Absent,
            broadcaster::{Broadcaster, Phase},
            ready::Ready,
            unmeasured::Unmeasured,
        },
        AppHost, MasterOutputsHandle, Packager,
    };
    use crate::broadcast::BroadcastBindMode;

    fn broadcaster<P>() -> Broadcaster<P>
    where
        P: Packager,
        P::Config: Default,
    {
        Broadcaster::new(P::Config::default())
    }

    fn host() -> AppHost {
        let pools = crate::pools::build(&crate::pools::PoolsSection::default()).expect("app pools");
        crate::pools::host(HostConfig::offline(pools).build()).expect("test host")
    }

    #[kithara::test]
    fn a_request_without_a_measured_rate_keeps_asking() {
        let mut bar = broadcaster::<Unmeasured>();
        let host = host();
        let mut master = MasterOutputsHandle::default();

        bar.toggle(&mut master);
        bar.poll(&host, &mut master);
        bar.poll(&host, &mut master);

        assert!(matches!(bar.phase, Phase::Requested));
    }

    #[kithara::test]
    fn the_bar_asks_its_packager_whether_this_build_can_go_on_air() {
        assert!(Broadcaster::<Ready>::is_available());
        assert!(
            !Broadcaster::<Absent>::is_available(),
            "a build with no packager offers no air controls",
        );
    }

    #[kithara::test]
    fn a_request_no_packager_can_serve_returns_the_bar_to_off() {
        let mut bar = broadcaster::<Absent>();
        let host = host();
        let mut master = MasterOutputsHandle::default();

        bar.toggle(&mut master);
        bar.poll(&host, &mut master);

        assert!(matches!(bar.phase, Phase::Off));
        assert!(!bar.is_on_air());
        assert!(bar.telemetry().last_error.is_some());
    }

    #[kithara::test]
    fn a_served_request_puts_the_bar_on_air_with_the_stream_url() {
        let mut bar = broadcaster::<Ready>();
        let host = host();
        let mut master = MasterOutputsHandle::default();

        bar.toggle(&mut master);
        assert!(!bar.is_on_air(), "a request is not yet a stream");
        bar.poll(&host, &mut master);

        assert!(bar.is_on_air());
        assert_eq!(bar.url(), Some(Ready::URL));
    }

    #[kithara::test]
    fn stopping_hands_over_a_job_and_finishes_only_on_completion() {
        let mut bar = broadcaster::<Ready>();
        let host = host();
        let mut master = MasterOutputsHandle::default();
        bar.toggle(&mut master);
        bar.poll(&host, &mut master);

        let stop = bar
            .toggle(&mut master)
            .expect("a running stream hands over its stop");
        assert!(matches!(bar.phase, Phase::Stopping));
        assert!(!bar.is_on_air());

        Ready::stop(stop.0);
        assert!(
            matches!(bar.phase, Phase::Stopping),
            "the bar waits for the drain to report back"
        );

        bar.complete_stop();
        assert!(matches!(bar.phase, Phase::Off));
    }

    #[kithara::test]
    fn toggling_a_pending_request_withdraws_it() {
        let mut bar = broadcaster::<Unmeasured>();
        let host = host();
        let mut master = MasterOutputsHandle::default();
        bar.toggle(&mut master);

        assert!(
            bar.toggle(&mut master).is_none(),
            "there is no stream to stop yet"
        );
        assert!(matches!(bar.phase, Phase::Off));

        bar.poll(&host, &mut master);
        assert!(
            matches!(bar.phase, Phase::Off),
            "a withdrawn request must not start on the next frame"
        );
    }

    #[kithara::test]
    fn bind_mode_defaults_to_loopback_and_rebinds_on_mode_change() {
        let (mut bar, host, mut master) = (
            broadcaster::<Ready>(),
            host(),
            MasterOutputsHandle::default(),
        );
        assert_eq!(bar.bind_mode(), BroadcastBindMode::Loopback);
        assert_eq!(
            (
                SocketAddr::from(BroadcastBindMode::Loopback),
                SocketAddr::from(BroadcastBindMode::Lan)
            ),
            (
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
            )
        );
        assert!(
            bar.set_bind_mode(&mut master, BroadcastBindMode::Lan)
                .is_none()
        );
        assert_eq!(bar.bind_mode(), BroadcastBindMode::Lan);
        bar.toggle(&mut master);
        bar.poll(&host, &mut master);
        let stop = bar
            .set_bind_mode(&mut master, BroadcastBindMode::Loopback)
            .expect("rebind");
        Ready::stop(stop.0);
        bar.complete_stop();
        assert!(matches!(bar.phase, Phase::Requested));

        let mut absent = broadcaster::<Absent>();
        absent.toggle(&mut master);
        absent.poll(&host, &mut master);
        assert!(
            matches!(absent.phase, Phase::Off)
                && absent.telemetry().last_error.as_deref() == Some("no packager in this build")
        );
    }
}
