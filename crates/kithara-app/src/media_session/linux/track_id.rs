mod consts {
    pub(super) const TRACK_ID_PREFIX: &str = "/io/kithara/track/";
}

#[must_use]
pub(crate) fn format_track_id(queue_rev: u64, idx: usize) -> String {
    let prefix = consts::TRACK_ID_PREFIX;
    format!("{prefix}{queue_rev}/{idx}")
}

#[must_use]
pub(crate) fn parse_track_id(path: &str) -> Option<(u64, usize)> {
    let rest = path.strip_prefix(consts::TRACK_ID_PREFIX)?;
    let mut parts = rest.split('/');
    let queue_rev = parts.next()?.parse().ok()?;
    let idx = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((queue_rev, idx))
}
