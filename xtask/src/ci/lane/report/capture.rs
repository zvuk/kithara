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

#[derive(Clone, Copy)]
pub(in crate::ci::lane) enum ReportTarget {
    Github,
    Gitlab,
    Local,
}

pub(crate) struct Capture {
    report: ChromiumReport,
    artifact: CiLaneArtifact,
}

impl Capture {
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

    pub(crate) fn env(&self) -> [(OsString, OsString); 2] {
        self.report.env()
    }

    pub(crate) fn finish(self, failed: bool) {
        if self.artifact.wanted(failed) {
            self.report.hand_over();
        } else {
            self.report.discard();
        }
    }
}

/// Appends `name=dir` to `GITHUB_ENV`; readers check suffix against short writes.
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
