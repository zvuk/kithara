use std::{
    io::{IsTerminal, stdout},
    sync::OnceLock,
};

fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some() {
            return false;
        }
        if std::env::var("KITHARA_AUDIT_COLOR")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("always"))
        {
            return true;
        }
        stdout().is_terminal()
    })
}

fn wrap(prefix: &str, body: &str) -> String {
    if enabled() {
        format!("\x1b[{prefix}m{body}\x1b[0m")
    } else {
        body.to_string()
    }
}

#[must_use]
pub fn bold(s: &str) -> String {
    wrap("1", s)
}

#[must_use]
pub fn dim(s: &str) -> String {
    wrap("2", s)
}

#[must_use]
pub fn red(s: &str) -> String {
    wrap("31", s)
}

#[must_use]
pub fn cyan(s: &str) -> String {
    wrap("36", s)
}

#[must_use]
pub fn green(s: &str) -> String {
    wrap("32", s)
}

#[must_use]
pub fn bold_green(s: &str) -> String {
    wrap("1;32", s)
}

#[must_use]
pub fn bold_red(s: &str) -> String {
    wrap("1;31", s)
}

#[must_use]
pub fn bold_yellow(s: &str) -> String {
    wrap("1;33", s)
}

#[must_use]
pub fn bold_cyan(s: &str) -> String {
    wrap("1;36", s)
}
