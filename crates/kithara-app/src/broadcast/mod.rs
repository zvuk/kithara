use std::net::{Ipv4Addr, SocketAddr};

mod bound;
pub(crate) mod qr;
mod state;

#[cfg_attr(
    all(feature = "broadcast", not(target_arch = "wasm32")),
    path = "live.rs"
)]
#[cfg_attr(
    not(all(feature = "broadcast", not(target_arch = "wasm32"))),
    path = "off.rs"
)]
mod engine;

pub(crate) use bound::Broadcaster;
pub(crate) use state::BroadcastTelemetry;

/// Loopback by default; LAN binds every interface on an ephemeral port.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BroadcastBindMode {
    #[default]
    Loopback,
    Lan,
}

impl BroadcastBindMode {
    #[must_use]
    pub(crate) fn socket_addr(self) -> SocketAddr {
        match self {
            Self::Loopback => SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            Self::Lan => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        }
    }
}
