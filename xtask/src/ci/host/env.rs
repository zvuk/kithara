use anyhow::{Result, bail};

use crate::ci::process::Process;

pub(crate) fn require_platform(os: &str, message: &str) -> Result<()> {
    if std::env::consts::OS != os {
        bail!("{message}");
    }
    Ok(())
}

pub(crate) fn require_root_uid(process: &Process) -> Result<()> {
    let uid = process.capture("/usr/bin/id", &["-u"], "current user id")?;
    if uid != "0" {
        bail!("run this command with sudo");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::require_platform;

    #[test]
    fn require_platform_keeps_the_caller_message() {
        let error = require_platform("not-this-os", "custom host message").expect_err("wrong os");
        assert_eq!(error.to_string(), "custom host message");
    }
}
