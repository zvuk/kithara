#![cfg(not(target_arch = "wasm32"))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    effects::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit},
    play::{
        CurveShape, DeckParameter, DeckProgram, DeckRefusal, FxTarget, ParameterKnot, PlayError,
        RouteKnob,
    },
    queue::QueueError,
    signal::SessionFrame,
    warp::WarpConfig,
};
use kithara::command::When;
use kithara_integration_tests::offline::{
    OfflinePlayer, OfflinePlayerOptions, asset_source, fx_slot,
};
use kithara_test_fixtures::assets;
use num_traits::ToPrimitive;

use crate::{
    deck_fx::{Curve, route_to},
    mix_tap::load_source,
};

mod cases;
mod fixture;
mod nonblocking;
mod regressions;
