mod batch;
mod clock;
mod core;
mod fade_events;
mod gain;
mod lane_retirement;
mod legacy_lifecycle;
mod legacy_metrics;
mod legacy_rate;
mod lifecycle;
mod media_time;
mod publication;
mod publication_retention;
mod seating;
mod vinyl_scratch;

use std::num::NonZeroU32;

use kithara_command::{Batch, Outcome, Receipt, Rejection, SendError, Sender, Seq, When};
use kithara_events::TrackId;
use kithara_platform::time::Duration;
use kithara_render::{
    CrossfadeSettings, Dispatched, DispatcherProtocol, LaneCommand, LaneProtocol,
    bridge::{
        DeckPart, DeckProtocol, DeckRefusal, Fade, FadeDir, PlaybackFault, Returned, Slot,
        SlotMark, SlotState,
    },
};
use kithara_signal::{FrameCount, SegmentId, SessionFrame};
use num_traits::ToPrimitive;

use self::core::{
    A, Answer, Arc, AssetStore, AudioChunkInfo, AudioObserverSlot, AudioSpec, B, ChannelConfig,
    DeckEvent, DeckMixSettings, DeckMixerConfig, DeckRig, DispatcherCommand, Inbox, LaneFrame,
    LoadRefusal, Pitch, Player, Port, ResourceConfig, ResourceSrc, Rig, SlotSnapshot, SpeedCurve,
    StretchKind, TestPools, TestTempDir, Track, answer_next, answer_track, arm_playing, channel,
    command_at_zero, frame, in_deck_pass, in_pass, item, kithara, lane, lane_applied,
    lane_commands, load, loaded, mock, opened_fixture, playing_mark, playing_prepared, pools,
    prepared_track, projecting_track, replace_lane_sender, rig, seated, settle, track, with_mixer,
};
use super::{
    super::{
        outbox::{Outbox, Settled, TrackReceipt},
        settings::{PlayerConfig, TrackSettings, TrackSettingsChange},
    },
    PlayerImpl, Position, TrackCommand, TrackStatus,
    geometry::curve_speed,
    seat::Seat,
    segment::Segment,
    state::{Lane, PlaybackAction, PlaybackOperation},
};
use crate::{OpenedTrack, PlayError, ResourceLoad, player::Track as _};
