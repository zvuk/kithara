use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use super::{CompilerCache, cache, lease};

/// Run one compilation phase, optionally holding its build target's lease.
///
/// # Errors
/// Returns an error for invalid arguments, an unavailable cache, or a failed lease or child launch.
pub fn run<I>(mut args: I, environment: &BTreeMap<OsString, OsString>) -> io::Result<ExitStatus>
where
    I: Iterator<Item = OsString>,
{
    let mode = args
        .next()
        .ok_or_else(|| io::Error::other("missing bootstrap mode"))?;
    let mode = if mode == "--bootstrap-runtime" {
        let runtime = args
            .next()
            .ok_or_else(|| io::Error::other("missing bootstrap runtime"))?;
        cache::finish_bootstrap(Path::new(&runtime))?;
        args.next()
            .ok_or_else(|| io::Error::other("missing bootstrap mode"))?
    } else {
        mode
    };
    let directory = match mode.to_str() {
        Some("lease") => {
            Some(PathBuf::from(args.next().ok_or_else(|| {
                io::Error::other("missing build directory")
            })?))
        }
        Some("cache") => None,
        _ => return Err(io::Error::other("invalid bootstrap mode")),
    };
    let phase = args
        .next()
        .ok_or_else(|| io::Error::other("missing compilation phase"))?;
    let program = args
        .next()
        .ok_or_else(|| io::Error::other("missing compilation command"))?;
    let mut command = Command::new(program);
    command.args(args).envs(environment);
    let cache = if directory.is_none() {
        CompilerCache::enter()?
    } else {
        None
    };
    if let Some(cache) = &cache {
        cache.apply(&mut command);
    }
    let result = match directory {
        Some(directory) => lease::run(&directory, &mut command),
        None => command.status(),
    };
    if let Some(cache) = cache {
        cache.record(&phase);
        let stopped = cache.finish();
        return completion_status(result, stopped);
    }
    result
}

fn completion_status(
    result: io::Result<ExitStatus>,
    stopped: io::Result<()>,
) -> io::Result<ExitStatus> {
    if result.as_ref().is_ok_and(ExitStatus::success) {
        stopped?;
    }
    result
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use super::*;

    #[test]
    fn failed_compilation_keeps_its_error_and_success_requires_a_drained_cache() {
        let failed_drain = || Err(io::Error::new(io::ErrorKind::BrokenPipe, "drain failed"));
        assert_eq!(
            completion_status(Ok(ExitStatus::from_raw(7 << 8)), failed_drain())
                .unwrap()
                .code(),
            Some(7)
        );
        assert_eq!(
            completion_status(
                Err(io::Error::from(io::ErrorKind::NotFound)),
                failed_drain()
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            completion_status(Ok(ExitStatus::from_raw(0)), failed_drain())
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(
            completion_status(Ok(ExitStatus::from_raw(0)), Ok(()))
                .unwrap()
                .success()
        );
    }
}
