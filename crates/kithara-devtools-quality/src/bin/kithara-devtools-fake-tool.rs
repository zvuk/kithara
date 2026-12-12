use std::{
    env, fs,
    io::{self, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    let Ok(executable) = env::current_exe() else {
        return fail("locating this executable");
    };
    let behaviour = executable.with_extension("behaviour");
    let Ok(text) = fs::read_to_string(&behaviour) else {
        return fail(&format!("reading {}", behaviour.display()));
    };
    let mut lines = text.splitn(3, '\n');
    let (Some(version), Some(code), Some(report)) = (lines.next(), lines.next(), lines.next())
    else {
        return fail("the behaviour file needs a version, an exit code and a report");
    };

    if env::args().nth(1).as_deref() == Some("--version") {
        return match writeln!(io::stdout(), "{version}") {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => fail("writing the version"),
        };
    }
    if write!(io::stdout(), "{report}").is_err() {
        return fail("writing the report");
    }
    let Ok(code) = code.trim().parse::<u8>() else {
        return fail("the behaviour file's second line is not an exit code");
    };
    ExitCode::from(code)
}

fn fail(what: &str) -> ExitCode {
    let _ = writeln!(io::stderr(), "kithara-devtools-fake-tool: {what}");
    ExitCode::from(2u8)
}
