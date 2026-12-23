#[cfg(target_os = "linux")]
mod adapter;
#[cfg(target_os = "linux")]
mod mpris;
mod track_id;

#[cfg(target_os = "linux")]
pub(crate) use adapter::LinuxMprisAdapter;
pub(crate) use track_id::{format_track_id, parse_track_id};
