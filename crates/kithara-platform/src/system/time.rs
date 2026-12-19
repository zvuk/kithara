pub use cpu_time::ThreadTime;
pub use tokio_time::sleep;
pub use web_time::Instant;

use crate::backend::tokio::backend::time as tokio_time;
pub use crate::common::time::{Duration, SystemTime, TimeoutError, WallInstant};

/// Await `future` with a real `tokio` timer deadline. Programs impose this
/// deadline on async work (for example a fetch total-timeout). Every
/// backend keeps it on the same clock as the awaited work.
///
/// # Errors
///
/// Returns [`TimeoutError`] if the future does not complete within `duration`.
pub async fn timeout<F>(duration: Duration, future: F) -> Result<F::Output, TimeoutError>
where
    F: Future,
{
    tokio_time::timeout(duration, future)
        .await
        .map_err(|_| TimeoutError)
}
