use kithara_ui::module::{TableColumn, TableColumnStyle};

pub const BPM: &str = "70.00";
/// What the sample settings section's segmented row offers.
pub const CHOICES: [&str; 3] = ["A", "B", "C"];
/// What the sample settings section's list row offers.
pub const LISTS: [&str; 3] = ["One", "Two", "Three"];
pub const BPM_VALUE: f32 = 70.0;
pub const CACHED_NORMALIZED: f64 = 0.47;
pub const CUES: &[f32] = &[0.27, 0.31];
pub const DURATION_SECS: f64 = 360.0;
pub const ENGINE_LOAD: f64 = 0.21;
pub const KEY: &str = "4m";
pub const KNOBS: [&str; 9] = [
    "demo.knob.26",
    "demo.knob.28",
    "demo.knob.34",
    "demo.knob.38",
    "demo.knob.start",
    "demo.fx.mono",
    "demo.fx.low",
    "demo.fx.mid",
    "demo.fx.high",
];
/// Where the owner of `demo.knob.start` resets it.
pub const KNOB_RESET: f64 = 0.975;
pub const LATENCY: &str = "5.3 MS";
pub const LOOP_REGION: [f32; 2] = [0.30, 0.34];
/// The tab of the rail that is open at first.
pub const RAIL_OPEN: &str = "waves";
/// Where the artwork page's fader starts, and - because a capture never
/// ticks - the frame both hosts photograph the scrubbed artwork at. Far
/// enough along its one second pass to stand at a plainly different frame
/// from the played one beside it.
pub const LOTTIE_SCRUB_START: f32 = 0.6;
/// Demo clock period, shared across all page motions. Wrapping keeps
/// seconds exact in `f32`.
/// A real application hands over its own monotonic time and never wraps.
pub const MOTION_CLOCK_PERIOD: f32 = 8.0;
/// Capture timestamp for the motion row. All tracks run four seconds, so
/// this matches [`MOTION_START`] (0.35) and shows one motion two ways.
pub const MOTION_CLOCK_START: f32 = 1.4;
/// Where every track starts, and - because a capture never ticks - the one
/// phase both hosts are photographed at. Away from either end, so the page
/// compares turned, scaled and moved ink rather than four identities.
pub const MOTION_START: f32 = 0.35;
/// How far a motion track travels per 16 ms tick: a full pass every two
/// seconds, slow enough to read and fast enough to see.
pub const MOTION_STEP: f32 = 0.008;
/// Seconds the motion clock advances per 16 ms tick.
pub const MOTION_TICK_SECS: f32 = 0.016;
pub const ON_AIR: &str = "ON AIR · DECK A";
pub const POSITION_SECS: f64 = 103.0;
pub const RECORD_TIME: &str = "00:42:18";
pub const REMAIN: &str = "−04:17";
/// Where the sprite page's fader starts, and - because a capture never
/// ticks - the frame both hosts photograph the scrubbed sheet at. Three
/// eighths of the way along, so the scrubbed sprite shows a different frame
/// from the played one beside it.
pub const SPRITE_SCRUB_START: f32 = 0.375;
pub const TABLE_LIBRARY: [bool; 9] = [true, true, true, true, true, true, true, false, false];
pub const TABLE_MICRO: [bool; 9] = [false, false, true, false, false, false, true, false, false];
pub const TABLE_QUEUE: [bool; 9] = [true, true, true, false, true, true, false, true, true];
pub const TABLE_QUEUE_PRESET: usize = 1;
pub const TEMPO: &str = "+0.0%";
pub const VIS_TICK_SECS: f64 = 0.016;
pub const WAVE_BUCKETS: u32 = 4_096;
/// Holes a pass spread over the track has not reached yet.
pub const WAVE_UNREADY: [[f32; 2]; 5] = [
    [0.09, 0.16],
    [0.30, 0.37],
    [0.44, 0.52],
    [0.58, 0.66],
    [0.79, 0.90],
];
pub const ZOOM: f64 = 0.12;

#[must_use]
pub fn table_columns() -> [TableColumn; 9] {
    [
        TableColumn::new("index", "#", TableColumnStyle::Index, 28.0, false),
        TableColumn::new("deck", "DECK", TableColumnStyle::Badge, 64.0, false),
        TableColumn::new("title", "TITLE", TableColumnStyle::Primary, 180.0, true),
        TableColumn::new(
            "artist",
            "ARTIST",
            TableColumnStyle::Secondary,
            200.0,
            false,
        ),
        TableColumn::new("bpm", "BPM", TableColumnStyle::Metric, 70.0, false),
        TableColumn::new("key", "KEY", TableColumnStyle::Mono, 56.0, false),
        TableColumn::new("time", "TIME", TableColumnStyle::Time, 70.0, false),
        TableColumn::new("energy", "ENERGY", TableColumnStyle::Meter, 110.0, false),
        TableColumn::new(
            "transition",
            "TRANSITION",
            TableColumnStyle::Transition,
            130.0,
            false,
        ),
    ]
}
