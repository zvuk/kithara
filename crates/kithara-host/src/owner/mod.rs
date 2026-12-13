mod base;
mod contract;
pub(crate) mod publication;
pub(crate) mod tempo;

pub use base::HostCore;
pub use contract::{DeckId, HostCommand, HostOwner, HostRegistration, HostSettled, PassClock};
pub use kithara_play::DeckControl;

#[cfg(all(
    test,
    feature = "offline",
    feature = "mock",
    not(target_arch = "wasm32")
))]
mod fx_rack_regressions;
#[cfg(all(
    test,
    feature = "offline",
    feature = "mock",
    not(target_arch = "wasm32")
))]
mod tempo_tests;
