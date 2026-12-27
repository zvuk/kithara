use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use tracing::warn;

use super::BuildCache;

pub enum Reclamation<'a> {
    Search(&'a dyn Fn() -> Result<Vec<PathBuf>>),
    Disabled,
}

fn disabled_refusal(volume: &Path, free: u64, required: u64, allowed: &[&Path]) -> String {
    let shortfall = required.saturating_sub(free);
    format!(
        "the volume holding {} has {free} bytes free and a job needs {required} bytes \
         (shortfall {shortfall}); direct-lane cache reclamation is disabled; \
         no cache search or deletion was attempted; allowed roots: {}",
        volume.display(),
        listed(allowed)
    )
}

fn refusal(
    volume: &Path,
    free: u64,
    required: u64,
    searched: &[&Path],
    reclaimed_from: usize,
) -> String {
    if reclaimed_from == 0 {
        return format!(
            "the volume holding {} has {free} bytes free and a job needs {required}; no \
             reclaimable build cache sits under {}, so the space is held by live work or by \
             trees the build-cache budget does not own",
            volume.display(),
            listed(searched)
        );
    }
    format!(
        "the volume holding {} has {free} bytes free after reclaiming from {reclaimed_from} \
         build cache(s); a job needs {required} bytes",
        volume.display()
    )
}

fn listed(paths: &[&Path]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(" or ")
}

fn free_bytes(path: &Path) -> Result<u64> {
    fs4::available_space(path)
        .with_context(|| format!("reading available space for {}", path.display()))
}

impl BuildCache {
    /// # Errors
    /// Returns an error if the volume cannot provide the requested space.
    pub fn admit(
        &self,
        volume: &Path,
        searched: &[&Path],
        reclamation: &Reclamation<'_>,
        required: u64,
        wait: Duration,
    ) -> Result<()> {
        if free_bytes(volume)? >= required {
            return Ok(());
        }
        let deadline = Instant::now() + wait;
        loop {
            let free = free_bytes(volume)?;
            let reclaimed_from = match reclamation {
                Reclamation::Search(roots) => {
                    Some(self.reclaim_shortfall(&roots()?, searched, free, required)?)
                }
                Reclamation::Disabled => None,
            };
            let free = free_bytes(volume)?;
            if free >= required {
                return Ok(());
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                let message = reclaimed_from.map_or_else(
                    || disabled_refusal(volume, free, required, searched),
                    |count| refusal(volume, free, required, searched, count),
                );
                bail!("{message}");
            };
            warn!(
                free_bytes = free,
                required_bytes = required,
                shortfall_bytes = required.saturating_sub(free),
                seconds_left = left.as_secs(),
                "waiting for the CI volume to give the job room"
            );
            thread::sleep(self.poll.min(left));
        }
    }

    fn reclaim_shortfall(
        &self,
        roots: &[PathBuf],
        searched: &[&Path],
        free: u64,
        required: u64,
    ) -> Result<usize> {
        if roots.is_empty() {
            warn!(
                free_bytes = free,
                required_bytes = required,
                searched = %listed(searched),
                "no reclaimable build cache to free before refusing the job"
            );
            return Ok(0);
        }
        let shortfall = required.saturating_sub(free);
        warn!(
            free_bytes = free,
            required_bytes = required,
            shortfall_bytes = shortfall,
            targets = roots.len(),
            "reclaiming build caches before refusing the job"
        );
        self.reclaim_at_least(roots, shortfall)?;
        Ok(roots.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_reclamation_refusal_reports_facts_without_inferring_occupancy() {
        let volume = Path::new("/ci/slots");
        assert_eq!(
            disabled_refusal(volume, 10, 20, &[volume]),
            "the volume holding /ci/slots has 10 bytes free and a job needs 20 bytes (shortfall 10); direct-lane cache reclamation is disabled; no cache search or deletion was attempted; allowed roots: /ci/slots"
        );
    }

    #[test]
    fn a_refusal_with_nothing_to_reclaim_does_not_claim_it_reclaimed() {
        let message = refusal(
            Path::new("/ci/builds/kithara.target/lint"),
            10,
            20,
            &[Path::new("/ci/workspaces/gitlab")],
            0,
        );

        assert!(
            !message.contains("after reclaiming"),
            "a reclaim that never had a candidate must not be reported as done: {message}"
        );
        assert!(
            message.contains("no reclaimable build cache sits under /ci/workspaces/gitlab"),
            "the refusal must name the root it found nothing under: {message}"
        );
    }

    #[test]
    fn a_refusal_names_every_directory_it_searched() {
        let message = refusal(
            Path::new("/cache/builds/lint-0"),
            10,
            20,
            &[Path::new("/cache/target"), Path::new("/cache/builds")],
            0,
        );

        assert!(
            message.contains("sits under /cache/target or /cache/builds"),
            "the refusal must name each directory it found nothing under: {message}"
        );
    }

    #[test]
    fn a_refusal_that_reclaimed_says_how_much_it_had_to_work_with() {
        let message = refusal(
            Path::new("/ci/builds/kithara.target/lint"),
            10,
            20,
            &[Path::new("/ci/workspaces/gitlab")],
            3,
        );

        assert!(
            message.contains("after reclaiming from 3 build cache(s)"),
            "the refusal must say how many caches it emptied: {message}"
        );
    }
}
