use std::{
    ffi::OsString,
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
};

use anyhow::{Context, Result};

#[cfg(unix)]
use super::chromium::ChromiumReport;
use crate::{
    ci::{build_dir::Target, environment::ci_in},
    config::{CiLaneArtifact, CiLaneConfig, LaneReport},
};

/// Where a captured lane report is staged once the lane ends.
#[derive(Clone, Copy)]
pub(in crate::ci::lane) enum ReportTarget {
    Github,
    Gitlab,
    Local,
}

/// A declared lane's report, captured for the run that writes it.
///
/// `ci lane` and `ci run` both take a declared lane through here, so either
/// way its steps are told where to write, and a wanted report is handed over
/// while the build the lane ran in is still held.
pub(crate) struct Capture {
    report: ChromiumReport,
    artifact: CiLaneArtifact,
}

impl Capture {
    /// Prepares the report `lane` declares for a run in the build `target`
    /// holds.
    ///
    /// The build is the one `Target::report_root` places reports in, so a CI
    /// job runs the lane only in a build it acquired. A GitHub job captures the
    /// report in its own `RUNNER_TEMP` and hands it to later steps while it
    /// still holds that build; anywhere else the report stays in the build it
    /// was written in.
    ///
    /// # Errors
    ///
    /// When the lane declares a report this run cannot capture.
    pub(crate) fn for_lane(
        lane: &CiLaneConfig,
        target: &Target,
        root: &Path,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Option<Self>> {
        let Some((artifact, report)) = lane
            .artifact
            .as_ref()
            .and_then(|artifact| artifact.report.map(|report| (artifact, report)))
        else {
            return Ok(None);
        };
        let text = |name: &str| var(name).and_then(|value| value.into_string().ok());
        let target_provider = if crate::job::github_in(&text) {
            ReportTarget::Github
        } else if crate::job::gitlab_in(&text) {
            ReportTarget::Gitlab
        } else {
            ReportTarget::Local
        };
        let build = target
            .report_root(root, ci_in(var))
            .with_context(|| format!("placing this run's {} report", report.name()))?;
        let report = match report {
            LaneReport::Chromium => ChromiumReport::prepare(&build, root, target_provider, var)
                .context("preparing this run's Chromium report")?,
        };
        Ok(Some(Self {
            report,
            artifact: artifact.clone(),
        }))
    }

    /// What the lane's steps are told about where to write the report.
    pub(crate) fn env(&self) -> [(OsString, OsString); 2] {
        self.report.env()
    }

    /// Hands the report over when a lane that ended this way wants it, and
    /// leaves it where it was captured otherwise. Failing to hand it over
    /// never fails the lane: the job's own check reports a missing copy.
    pub(crate) fn finish(self, failed: bool) {
        if self.artifact.wanted(failed) {
            self.report.hand_over();
        } else {
            self.report.discard();
        }
    }
}

/// Tells later steps, through `GITHUB_ENV`, that `name` is this job's copy in
/// `dir`. A job cancelled before telling tells nothing.
///
/// The line goes out in one call, yet a short write can still leave part of
/// the path behind; a reader that needs the whole path checks how it ends.
pub(in crate::ci::lane) fn announce(env_file: &Path, name: &str, dir: &Path) -> io::Result<()> {
    let dir = dir
        .to_str()
        .filter(|dir| !dir.contains(['\r', '\n']))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the copy's path is not one line",
            )
        })?;
    let mut file = OpenOptions::new().append(true).open(env_file)?;
    file.write_all(format!("{name}={dir}\n").as_bytes())
}

/// Capturing a report reads its directories through descriptors held from
/// their creation, which this platform does not offer.
#[cfg(not(unix))]
enum ChromiumReport {}

#[cfg(not(unix))]
impl ChromiumReport {
    fn prepare(
        _build: &Path,
        _root: &Path,
        _target: ReportTarget,
        _var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        anyhow::bail!("a Chromium report is captured on Unix only")
    }

    fn env(&self) -> [(OsString, OsString); 2] {
        match *self {}
    }

    fn hand_over(self) {
        match self {}
    }

    fn discard(self) {
        match self {}
    }
}
