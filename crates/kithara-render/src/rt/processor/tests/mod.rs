mod arena_contracts;
mod core;
mod deck_source;
mod eq_programs;
mod filter;
mod filter_programs;
mod fx_sends;
mod fx_units;
mod legacy_fixture;
mod musical_fade;
mod no_sync_deadline;
mod output_meter;
mod player_processor_internal;
mod programs;
#[cfg(feature = "usdt")]
mod publication_read;
mod rt_click;
mod rt_metrics;
mod snapshot_contracts;
mod stop;
mod transport;
mod zero_fade;

use std::num::{NonZeroU32, NonZeroUsize};

use firewheel::node::{ProcBuffers, ProcInfo};
use kithara_command::Seq;
use kithara_dsp::param::SmootherConfig;
use kithara_signal::SegmentId;
use kithara_test_utils::kithara;

use self::core::*;
use super::{
    super::{context::read_render_context, track::PlayerTrack},
    shape::{BufferGeometryError, StreamShape},
};
use crate::bridge::{DeckEvent, SessionInbox, Slot, SlotState};
