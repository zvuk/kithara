#![forbid(unsafe_code)]

pub use kithara_integration_tests::bufpool_ext;
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod flac_realtime_player_continuity;
