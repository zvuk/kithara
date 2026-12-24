use std::{env, ffi::OsStr};

use crate::consts;

fn in_ci() -> bool {
    set(env::var_os("CI").as_deref())
}

fn set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// Env vars Clippy must unset for caching.
#[must_use]
pub fn clippy_cleared() -> &'static [&'static str] {
    clippy_cleared_for(in_ci())
}

/// Clears incremental vars in CI so `sccache` does not abort.
const fn clippy_cleared_for(in_ci: bool) -> &'static [&'static str] {
    if in_ci {
        &[]
    } else {
        &[consts::WRAPPER, consts::INCREMENTAL]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ci_clippy_run_keeps_the_shared_cache() {
        assert!(clippy_cleared_for(true).is_empty());
    }

    #[test]
    fn a_workstation_clippy_run_trades_the_cache_for_incremental() {
        assert_eq!(
            clippy_cleared_for(false),
            [consts::WRAPPER, consts::INCREMENTAL]
        );
    }
}
