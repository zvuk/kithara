mod base;
pub(crate) mod publication;
pub(crate) mod tempo;

pub use base::HostCore;
pub use kithara_play::DeckControl;

pub use crate::contract::{
    DeckId, HostCommand, HostOwner, HostRegistration, HostSettled, PassClock,
};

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
