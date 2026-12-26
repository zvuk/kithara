mod consts {
    pub(super) const TRACK_ID_PREFIX: &str = "/io/kithara/track/";
}

#[must_use]
pub(crate) fn format_track_id(deck_tag: u64, queue_rev: u64, idx: usize) -> String {
    let prefix = consts::TRACK_ID_PREFIX;
    // Queue revisions are local to a deck. Keep both values in one path segment.
    let revision = (u128::from(deck_tag) << u64::BITS) | u128::from(queue_rev);
    format!("{prefix}{revision}/{idx}")
}

#[must_use]
pub(crate) fn parse_track_id(path: &str) -> Option<(u64, u64, usize)> {
    let rest = path.strip_prefix(consts::TRACK_ID_PREFIX)?;
    let (revision, index) = rest.split_once('/')?;
    let revision = revision.parse::<u128>().ok()?;
    let deck_tag = u64::try_from(revision >> u64::BITS).ok()?;
    let queue_rev = u64::try_from(revision & u128::from(u64::MAX)).ok()?;
    let idx = index.parse().ok()?;
    (format_track_id(deck_tag, queue_rev, idx) == path).then_some((deck_tag, queue_rev, idx))
}
