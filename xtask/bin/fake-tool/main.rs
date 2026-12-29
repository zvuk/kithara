//! Multi-role test double for external programs `xtask` spawns.
//! A `<path>.sh` beside an absolute invocation runs with `/bin/sh` instead.

use std::{env, fs::OpenOptions, io::Write as _, path::Path, process::ExitCode};

#[cfg(unix)]
mod kache;

mod consts {
    pub(super) const TRACE: &str = "KITHARA_TEST_TRACE";
    pub(super) const SCENARIO: &str = "KITHARA_TEST_SCENARIO";
    /// Comma-separated `role:first-arg:scenario=exit_code` rules (`*` wildcard).
    pub(super) const RULES: &str = "KITHARA_TEST_RULES";
    pub(super) const STDOUT: &str = "KITHARA_TEST_STDOUT";
    pub(super) const STDERR: &str = "KITHARA_TEST_STDERR";
}

fn main() -> ExitCode {
    #[cfg(unix)]
    if env::args().nth(1).as_deref() == Some("--kache-stats-socket") {
        return kache::serve().unwrap_or_else(|_| fail("serving compiler-cache statistics"));
    }
    #[cfg(unix)]
    if env::args().nth(1).as_deref() == Some("--kache-start") {
        return match kache::start() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => fail("starting compiler-cache socket"),
        };
    }
    #[cfg(unix)]
    if let Some(script) = installed_script() {
        return run_script(&script);
    }
    let role = env::args_os()
        .next()
        .map(|argv0| {
            Path::new(&argv0)
                .file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let args: Vec<String> = env::args().skip(1).collect();
    let first = args.first().map_or("", String::as_str);
    let scenario = env::var(consts::SCENARIO).unwrap_or_default();

    if let Some(path) = env::var_os(consts::TRACE) {
        let opened = OpenOptions::new().create(true).append(true).open(path);
        match opened {
            Ok(mut file) => {
                if writeln!(file, "{}", args.join(" ")).is_err() {
                    return fail("appending to the trace file");
                }
            }
            Err(_) => return fail("opening the trace file"),
        }
    }
    if let Some(text) = env::var_os(consts::STDOUT) {
        print!("{}", text.to_string_lossy());
    }
    if let Some(text) = env::var_os(consts::STDERR) {
        eprint!("{}", text.to_string_lossy());
    }
    let code = exit_code(
        &env::var(consts::RULES).unwrap_or_default(),
        &role,
        first,
        &scenario,
    );
    #[cfg(unix)]
    if code == 0
        && role == "kache"
        && args == ["daemon", "start"]
        && let Err(error) = kache::start()
    {
        eprintln!("{error}");
        return fail("starting compiler-cache socket");
    }
    ExitCode::from(code)
}

#[cfg(unix)]
fn installed_script() -> Option<std::path::PathBuf> {
    let invoked = std::path::PathBuf::from(env::args_os().next()?);
    if !invoked.is_absolute() {
        return None;
    }
    let mut script = invoked.into_os_string();
    script.push(".sh");
    let script = std::path::PathBuf::from(script);
    script.is_file().then_some(script)
}

#[cfg(unix)]
fn run_script(script: &Path) -> ExitCode {
    use std::os::unix::process::CommandExt as _;

    let error = std::process::Command::new("/bin/sh")
        .arg(script)
        .args(env::args_os().skip(1))
        .exec();
    eprintln!("{error}");
    fail("running the installed script")
}

fn fail(what: &str) -> ExitCode {
    eprintln!("fake-tool: {what}");
    ExitCode::from(2u8)
}

fn exit_code(rules: &str, role: &str, argument: &str, scenario: &str) -> u8 {
    for rule in rules.split(',').filter(|rule| !rule.is_empty()) {
        let Some((pattern, code)) = rule.split_once('=') else {
            continue;
        };
        let mut parts = pattern.split(':');
        let matches = [role, argument, scenario].into_iter().all(|actual| {
            parts
                .next()
                .is_none_or(|want| want == "*" || want == actual)
        });
        if matches {
            return code.parse().unwrap_or(0);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::exit_code;

    #[test]
    fn the_first_matching_rule_wins() {
        let rules = "sccache:--stop-server:stop-failure=7,sccache:*:*=0";

        assert_eq!(
            exit_code(rules, "sccache", "--stop-server", "stop-failure"),
            7
        );
        assert_eq!(exit_code(rules, "sccache", "--stop-server", "success"), 0);
        assert_eq!(exit_code(rules, "colima", "fstrim", "success"), 0);
    }

    #[test]
    fn an_empty_rule_set_succeeds() {
        assert_eq!(exit_code("", "anything", "anything", "anything"), 0);
    }
}
