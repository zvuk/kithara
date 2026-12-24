#![forbid(unsafe_code)]
#![recursion_limit = "256"]

pub use kithara_integration_tests::bufpool_ext;
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod append_while_playing;
mod architecture_flow;
mod auto_advance;
mod clear_then_replay;
mod duplicate_src_in_queue;
mod early_seek_size_withheld_advance;
mod file_replay_from_warm_cache;
mod first_pcm;
mod full_playthrough_census;
mod hls_buffered_span;
mod loader_lanes;
mod loader_starvation;
mod local_file_recovery;
mod local_track_plays;
mod mp3_plays_to_its_end;
mod next_crossfade_hands_over_transport;
mod output_meter_readers;
mod packaged_drm_seek;
mod play_before_the_load_lands;
mod player_queue_api_regressions;
mod playlist_stall_fails_load;
mod remote_uri_downloader;
mod select_after_eof;
mod source_changes;
mod track_switch_race;
mod user_simulation;

mod live_radio;

mod loaded_ranges_absolute;

mod terminal_cause;
mod transient_failure_no_permanent_skip;
