mod arena_contracts;
mod core;
mod deck_source;
mod eq_programs;
mod filter;
mod filter_programs;
mod fx_sends;
mod fx_units;
mod legacy_fixture;
mod material_cut;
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
mod takeover;
mod transitions;
mod transport;
mod zero_fade;

use std::num::{NonZeroU32, NonZeroUsize};

use firewheel::node::{ProcBuffers, ProcInfo};
use kithara_command::Seq;
use kithara_dsp::param::SmootherConfig;
use kithara_signal::SegmentId;
use kithara_test_utils::kithara;

use self::core::{
    A, AudioSpec, B, BLOCK, Batch, CrossfadeCurve, CrossfadeSettings, DeckEqChange,
    DeckMixerConfig, DeckPart, DeckRefusal, DeckReply, Duration, EqConfig, Fade, FadeDir, GainDb,
    InstantSamples, LEVEL, Outcome, OutputContext, PacketRing, PcmPacket, ProcStore, RATE,
    Rejection, Returned, Seconds, SessionEpoch, SessionFrame, TestEnds, TestMixer, ToPrimitive,
    When, assert_applied_at, assert_stopped_once, at, cast, chunk, constant_half, dc_start,
    eq_layout, frame_at, mixer, mixer_with_config, mixer_with_shape, mixer_without_declick,
    outcome_of, pcm, pcm_samples, pcm_start, pools, proc_info, receipts, render, render_frames,
    render_frames_in, render_realtime, render_stereo, send, send_on, shape, start_dc,
};
use super::{
    super::{context::read_render_context, track::PlayerTrack},
    shape::{BufferGeometryError, StreamShape},
};
use crate::bridge::{DeckEvent, SessionInbox, Slot, SlotState};
