use kithara_devtools_lease::Protocol;

pub const FILE: &str = ".kithara-job-lease";
pub const HEARTBEAT: &str = ".kithara-job-heartbeat";
pub const PROTOCOL: Protocol<'static> = Protocol::new(".kithara-job");
