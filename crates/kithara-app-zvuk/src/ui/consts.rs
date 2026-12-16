use kithara_platform::time::Duration;

pub(super) const ID: &str = "zvuk";
pub(super) const PAGE: &str = "zvuk-page.kmodule.ron";
pub(super) const SECTION: &str = "zvuk-account.kmodule.ron";
pub(super) const SEARCH: &str = "search";
pub(super) const LIKED: &str = "liked";
pub(super) const PLAYLISTS: &str = "playlists";
pub(super) const PLAYLIST_PREFIX: &str = "playlist:";
pub(super) const DEBOUNCE_MS: u64 = 300;
/// Upper bound when a server's `Retry-After` overflows `Instant::checked_add`.
pub(super) const MAX_RETRY_AFTER: Duration = Duration::from_secs(86_400);
