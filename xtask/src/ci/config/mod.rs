mod host;
mod pins;
mod profile;
mod staged;
mod token;

#[cfg(test)]
pub(crate) use host::MacosGuest;
pub(crate) use host::{
    PipelineCheckoutCleanup, WindowsGuest, checkout_project_segments, default_build_cache_size,
    default_cleanup_deadline_seconds, default_job_room_wait_seconds, default_log_limit_bytes,
    is_whole_gigabytes, parse_build_cache_size,
};
pub(crate) use pins::{CiPins, planned_pins, required_pin};
pub(crate) use profile::CiConfig;
#[cfg(test)]
pub(crate) use profile::fixture;
pub(crate) use staged::{StagedToml, stage_toml};
pub(crate) use token::is_simple_token;
