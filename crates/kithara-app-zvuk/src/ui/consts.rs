use kithara_platform::time::Duration;

pub(super) const ID: &str = "zvuk";
pub(super) const PAGE: &str = "zvuk-page.kmodule.ron";
pub(super) const SECTION: &str = "zvuk-account.kmodule.ron";
pub(super) const SEARCH: &str = "search";
pub(super) const LIKED: &str = "liked";
pub(super) const PLAYLISTS: &str = "playlists";
pub(super) const PLAYLIST_PREFIX: &str = "playlist:";
pub(super) const DEBOUNCE_MS: u64 = 300;
/// Longest cooldown a server's `Retry-After` can impose; a longer one would overflow `Instant`.
pub(super) const MAX_COOLDOWN: Duration = Duration::from_secs(86_400);
