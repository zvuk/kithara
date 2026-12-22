use std::{
    collections::VecDeque,
    num::{NonZeroU32, NonZeroUsize},
};

#[cfg(feature = "stretch-identity")]
use kithara_audio::SourceEnd;
use kithara_audio::{
    AudioReadError, AudioSource, Fetch, SeekOutcome, SourceDiscontinuity, TrackFailureKind,
    TrackStep,
};
#[cfg(any(
    feature = "stretch-identity",
    feature = "stretch-signalsmith",
    feature = "stretch-bungee"
))]
use kithara_command::Batch;
use kithara_command::{ChannelConfig, Outcome, Rejection, When, channel};
use kithara_platform::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use kithara_signal::{AudioChunk, AudioSpec, SegmentId, SourceSpan};
use kithara_sync::SpeedCurve;
#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
use kithara_test_fixtures::play_fixtures::half;
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
use kithara_test_fixtures::play_fixtures::{negative_half, three_quarter};
use kithara_test_fixtures::play_fixtures::{negative_quarter, quarter};
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
use kithara_test_utils::bufpool::pools_with_budget;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::StretchKind;
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
use kithara_warp::WarpCapabilities;
#[cfg(any(
    feature = "stretch-signalsmith",
    feature = "stretch-bungee",
    feature = "stretch-glide"
))]
use num_traits::AsPrimitive;

use super::core::*;
use crate::{LaneCommand, LaneFrame, LaneProtocol, LaneSetup};

#[cfg(any(feature = "stretch-signalsmith", feature = "stretch-bungee"))]
mod clock;
mod consts;
mod doubles;
mod flow;
mod lane;
mod packets;
mod range;
use doubles::*;
