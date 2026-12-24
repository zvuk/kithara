use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};

use super::BuildDir;
use crate::{
    ci::{
        build_cache,
        environment::{CacheTrust, ci_in},
    },
    consts,
};

/// A lane asking for a build directory of its own, and how long that
/// directory keeps a build unit the lane stopped using.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LaneTarget<'a> {
    pub(crate) name: &'a str,
    pub(crate) window: Duration,
}

/// Where a lane builds. These are two environments, not two tries: each
/// has exactly one answer.
#[derive(Debug)]
pub(crate) enum Target {
    /// A CI job. The executor names the build root, and the lane holds a
    /// trust-scoped slot behind its alias. Slots sit in the trust directory
    /// unless shared elsewhere.
    Alias {
        alias: PathBuf,
        build: Box<BuildDir>,
    },
    /// Anywhere else: wherever Cargo was told to build, or the checkout.
    Named(Option<PathBuf>),
}

impl Target {
    /// Enters `lane`'s build directory when `var` reads a CI job's
    /// environment, and links the checkout's `target` to it.
    ///
    /// # Errors
    ///
    /// When the build directory cannot be entered or the checkout's `target`
    /// cannot be linked to it.
    pub(crate) fn enter(
        checkout: &Path,
        lane: LaneTarget<'_>,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        Self::enter_with(checkout, lane, var, &|_| Ok(()))
    }

    /// Admits a declared lane on its slots volume before taking a slot.
    ///
    /// # Errors
    ///
    /// Fails if admission refuses the lane or its target cannot be entered.
    pub(crate) fn enter_admitted(
        checkout: &Path,
        lane: LaneTarget<'_>,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        Self::enter_with(checkout, lane, var, &|slots| {
            build_cache::admit_lane(slots, var)
        })
    }

    /// Restores artifacts before the held build claims source stamps.
    ///
    /// # Errors
    ///
    /// Fails if restoration or the source claim fails.
    pub(crate) fn claim_after<T>(
        &mut self,
        checkout: &Path,
        restore: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        match self {
            Self::Alias { build, .. } => build.claim_after(checkout, restore),
            Self::Named(_) => restore(),
        }
    }

    fn enter_with(
        checkout: &Path,
        lane: LaneTarget<'_>,
        var: &dyn Fn(&str) -> Option<OsString>,
        admit: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<Self> {
        match var("CARGO_TARGET_DIR") {
            Some(root) if ci_in(var) => {
                let trust = CacheTrust::read(var)?;
                let root = scoped_root(&PathBuf::from(root), trust);
                let alias = root.join(consts::BUILD_ALIAS);
                let slots = var(consts::BUILD_SLOTS_ENV).map_or_else(
                    || root.clone(),
                    |slots| scoped_root(&PathBuf::from(slots), trust),
                );
                admit(&slots)?;
                let build = BuildDir::acquire(&alias, &slots, lane.name, lane.window)?;
                if let Some(slot) = exposed_slot(&build) {
                    expose_build_target(checkout, slot)?;
                }
                Ok(Self::Alias {
                    alias,
                    build: Box::new(build),
                })
            }
            named => Ok(Self::Named(named.map(PathBuf::from))),
        }
    }

    /// The directory Cargo is told to build in, when this process names one.
    pub(crate) fn cargo_dir(&self) -> Option<&Path> {
        match self {
            Self::Alias { alias, .. } => Some(alias),
            Self::Named(dir) => dir.as_deref(),
        }
    }

    /// Where a run writes reports: a held target's build, else the checkout's
    /// `target`. Nextest, Android, and xcresult reports live there even if
    /// `CARGO_TARGET_DIR` differs.
    ///
    /// # Errors
    ///
    /// When a CI job names its target instead of getting one.
    pub(crate) fn report_root(&self, checkout: &Path, ci: bool) -> Result<PathBuf> {
        match self {
            Self::Alias { build, .. } => {
                Ok(exposed_slot(build).map_or_else(|| checkout.join("target"), Path::to_path_buf))
            }
            Self::Named(_) if ci => bail!("a CI report producer needs an acquired target"),
            Self::Named(_) => Ok(checkout.join("target")),
        }
    }
}

fn scoped_root(root: &Path, trust: CacheTrust) -> PathBuf {
    root.join(trust.as_str())
}

fn exposed_slot(build: &BuildDir) -> Option<&Path> {
    (!cfg!(windows)).then(|| build.path().as_path())
}

/// Links the checkout's `target` to the build directory, so reports and
/// artifacts collected from the checkout find what Cargo built there. The
/// checkout is the job's own, so whatever stands at `target` is replaced.
/// Windows keeps its build target in the checkout.
fn expose_build_target(checkout: &Path, build: &Path) -> Result<()> {
    let target = checkout.join("target");
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::remove_file(&target)
                .with_context(|| format!("replacing stale CI target link {}", target.display()))?;
        }
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(&target)
                .with_context(|| format!("removing legacy checkout target {}", target.display()))?;
        }
        Ok(_) => bail!("CI target path is not a directory: {}", target.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading CI target link {}", target.display()));
        }
    }
    target_link::create(build, &target)
}

#[cfg(unix)]
mod target_link {
    use std::path::Path;

    use anyhow::{Context, Result};

    pub(super) fn create(backing: &Path, target: &Path) -> Result<()> {
        std::os::unix::fs::symlink(backing, target).with_context(|| {
            format!(
                "linking stable CI target {} to {}",
                target.display(),
                backing.display()
            )
        })
    }
}

#[cfg(not(unix))]
mod target_link {
    use std::path::Path;

    use anyhow::Result;

    pub(super) fn create(_backing: &Path, _target: &Path) -> Result<()> {
        unreachable!("Windows keeps its build target in the checkout")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::build_dir::fixture::git_checkout;

    fn environment<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    fn lane() -> LaneTarget<'static> {
        LaneTarget {
            name: "lint",
            window: consts::DAY,
        }
    }

    #[test]
    fn lane_admission_receives_the_resolved_slots_before_entering() {
        for separate_slots in [false, true] {
            let checkout = git_checkout(&[]);
            let root = tempfile::tempdir().unwrap();
            let cargo = root.path().join("cargo");
            let slots = root.path().join("slots");
            let reads = std::cell::Cell::new(0);
            let var = |name: &str| match name {
                "CI" => Some("true".into()),
                "CARGO_TARGET_DIR" => {
                    reads.set(reads.get() + 1);
                    Some(cargo.as_os_str().to_owned())
                }
                consts::BUILD_SLOTS_ENV if separate_slots => Some(slots.as_os_str().to_owned()),
                _ => None,
            };
            let expected = if separate_slots {
                slots.join(CacheTrust::Quarantine.as_str())
            } else {
                cargo.join(CacheTrust::Quarantine.as_str())
            };
            let asked = std::cell::Cell::new(false);
            let admit = |volume: &Path| {
                assert_eq!(volume, expected.as_path());
                assert!(!cargo.exists());
                assert!(!slots.exists());
                asked.set(true);
                Err(anyhow::anyhow!("refused before entering a slot"))
            };

            assert!(Target::enter_with(checkout.path(), lane(), &var, &admit).is_err());
            assert!(asked.get());
            assert_eq!(
                reads.get(),
                1,
                "the target owner resolves the Cargo root once"
            );
            assert!(!cargo.exists());
            assert!(!slots.exists());
        }
    }

    #[test]
    fn admitted_entry_keeps_named_targets_outside_ci() {
        let checkout = git_checkout(&[]);
        let root = tempfile::tempdir().unwrap();
        let target = Target::enter_admitted(
            checkout.path(),
            lane(),
            &environment(&[("CARGO_TARGET_DIR", root.path().to_str().unwrap())]),
        )
        .unwrap();

        assert!(matches!(target, Target::Named(Some(path)) if path == root.path()));
        assert!(fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    mod admission {
        use super::*;

        #[test]
        fn an_entered_slot_stays_available_when_admission_has_no_cleanup_proof() {
            let checkout = git_checkout(&[]);
            let root = tempfile::tempdir().unwrap();
            let cargo = root.path().join("cargo");
            let slots = root.path().join("slots");
            let private = root.path().join("private-neighbor");
            fs::create_dir(&cargo).unwrap();
            fs::create_dir(&private).unwrap();
            fs::write(private.join("sentinel"), "private data").unwrap();
            let initial = Target::enter(
                checkout.path(),
                lane(),
                &environment(&[
                    ("CI", "true"),
                    ("CARGO_TARGET_DIR", cargo.to_str().unwrap()),
                    (consts::BUILD_SLOTS_ENV, slots.to_str().unwrap()),
                ]),
            )
            .unwrap();
            let Target::Alias { build, .. } = &initial else {
                panic!("a CI slot")
            };
            let path = build.path().clone();
            fs::create_dir_all(path.join("debug")).unwrap();
            fs::write(path.join("debug/artifact"), "reusable").unwrap();
            drop(initial);
            let required = u64::MAX.to_string();
            let scoped_slots = slots.join(CacheTrust::Quarantine.as_str());

            let error = Target::enter_admitted(
                checkout.path(),
                lane(),
                &environment(&[
                    ("CI", "true"),
                    ("CARGO_TARGET_DIR", cargo.to_str().unwrap()),
                    (consts::BUILD_SLOTS_ENV, slots.to_str().unwrap()),
                    (consts::JOB_ROOM_BYTES_ENV, &required),
                    (consts::JOB_ROOM_WAIT_ENV, "0"),
                ]),
            )
            .unwrap_err();

            let message = format!("{error:#}");
            assert!(message.contains(scoped_slots.to_str().unwrap()));
            assert!(message.contains(&format!("a job needs {required} bytes")));
            assert!(message.contains("bytes free"));
            assert!(message.contains("shortfall"));
            assert!(message.contains("direct-lane cache reclamation is disabled"));
            assert!(message.contains("no cache search or deletion was attempted"));
            assert!(!message.contains("no reclaimable build cache"));
            assert!(!message.contains("the space is held by live work"));
            assert!(!message.contains("private-neighbor"));
            assert_eq!(
                fs::read_to_string(path.join("debug/artifact")).unwrap(),
                "reusable"
            );
            assert_eq!(
                fs::read_to_string(private.join("sentinel")).unwrap(),
                "private data"
            );
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(build_cache::lock_beside(&path))
                .unwrap();
            let _available = kithara_devtools::lock::FileLock::try_exclusive(lock).unwrap();
            assert!(!scoped_slots.join("lint-1").exists());
        }
    }

    /// A CI job is told its build root, the path both layouts a host serves
    /// are told, and builds behind the alias inside it. Anywhere else the
    /// directory Cargo was told is where it builds.
    #[cfg(unix)]
    #[test]
    fn only_a_ci_job_builds_behind_the_alias_in_the_root_cargo_was_told() {
        let checkout = git_checkout(&[]);
        let builds = tempfile::tempdir().unwrap();
        let root = builds.path().to_str().unwrap();

        match Target::enter(
            checkout.path(),
            lane(),
            &environment(&[("CARGO_TARGET_DIR", root)]),
        )
        .unwrap()
        {
            Target::Named(Some(dir)) => assert_eq!(dir, builds.path()),
            other => panic!("outside a CI job a lane builds where Cargo was told, not {other:?}"),
        }
        assert!(
            fs::read_dir(builds.path()).unwrap().next().is_none(),
            "outside a CI job nothing is made in the root Cargo was told"
        );

        match Target::enter(
            checkout.path(),
            lane(),
            &environment(&[("CI", "true"), ("CARGO_TARGET_DIR", root)]),
        )
        .unwrap()
        {
            Target::Alias { alias, build } => {
                let scoped = builds.path().join(CacheTrust::Quarantine.as_str());
                assert_eq!(alias, scoped.join(consts::BUILD_ALIAS));
                assert_eq!(build.path().parent(), Some(scoped.as_path()));
            }
            other @ Target::Named(_) => {
                panic!("a CI job builds behind its executor's alias, not {other:?}")
            }
        }
        assert!(matches!(
            Target::enter(checkout.path(), lane(), &environment(&[("CI", "true")])).unwrap(),
            Target::Named(None)
        ));
    }

    /// Runners that share their lanes' builds are told where those are; the
    /// alias Cargo is told stays in the job's own root.
    #[cfg(unix)]
    #[test]
    fn a_job_told_where_lanes_build_takes_a_slot_there_behind_its_own_alias() {
        let checkout = git_checkout(&[]);
        let builds = tempfile::tempdir().unwrap();
        let slots = tempfile::tempdir().unwrap();

        let target = Target::enter(
            checkout.path(),
            lane(),
            &environment(&[
                ("CI", "true"),
                ("CARGO_TARGET_DIR", builds.path().to_str().unwrap()),
                (consts::BUILD_SLOTS_ENV, slots.path().to_str().unwrap()),
            ]),
        )
        .unwrap();

        let Target::Alias { alias, build } = target else {
            panic!("a CI job builds behind its executor's alias, not {target:?}");
        };
        let scoped_alias = builds.path().join(CacheTrust::Quarantine.as_str());
        let scoped_slots = slots.path().join(CacheTrust::Quarantine.as_str());
        assert_eq!(alias, scoped_alias.join(consts::BUILD_ALIAS));
        assert_eq!(build.path().parent(), Some(scoped_slots.as_path()));
        assert_eq!(fs::read_link(&alias).unwrap(), *build.path());
    }

    #[cfg(unix)]
    #[test]
    fn jobs_build_at_their_physical_backing_and_expose_reports_in_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let first = root.path().join("cache/job-4711/cargo");
        let second = root.path().join("cache/job-4712/cargo");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("Cargo.toml"), "[workspace]").unwrap();
        fs::create_dir_all(project.join("target/xtask-self-cache")).unwrap();
        fs::write(project.join("target/stale"), "legacy checkout target").unwrap();
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        expose_build_target(&project, &first).unwrap();
        fs::write(project.join("target/first"), "owned by the first job").unwrap();
        expose_build_target(&project, &second).unwrap();
        fs::write(project.join("target/second"), "owned by the second job").unwrap();

        assert_eq!(
            fs::canonicalize(project.join("target")).unwrap(),
            fs::canonicalize(&second).unwrap()
        );
        assert!(!first.join("stale").exists());
        assert!(first.join("first").is_file());
        assert!(!first.join("second").exists());
        assert!(second.join("second").is_file());
        assert!(!second.join("first").exists());
    }

    #[cfg(unix)]
    #[test]
    fn one_build_keeps_its_native_output_path_across_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let backing = root.path().join("lane/cargo");
        fs::create_dir_all(&backing).unwrap();
        for name in ["checkout-0", "checkout-1"] {
            let checkout = root.path().join(name);
            fs::create_dir_all(&checkout).unwrap();
            expose_build_target(&checkout, &backing).unwrap();
            assert_eq!(
                fs::canonicalize(checkout.join("target")).unwrap(),
                fs::canonicalize(&backing).unwrap()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolved_trust_separates_retained_slots_and_aliases() {
        let checkout = git_checkout(&[]);
        let builds = tempfile::tempdir().unwrap();
        let old = builds.path().join("lint-0");
        fs::create_dir_all(old.join("debug")).unwrap();
        fs::write(old.join("debug/artifact"), "unscoped").unwrap();

        let enter = |trust: &'static str| {
            Target::enter(
                checkout.path(),
                lane(),
                &environment(&[
                    ("CI", "true"),
                    ("CARGO_TARGET_DIR", builds.path().to_str().unwrap()),
                    ("KITHARA_CACHE_TRUST", trust),
                ]),
            )
            .unwrap()
        };

        let quarantine = enter("quarantine");
        let Target::Alias {
            alias: quarantine_alias,
            build: quarantine_build,
        } = &quarantine
        else {
            panic!("a CI job builds behind its trust alias");
        };
        let quarantine_slot = quarantine_build.path().clone();
        let quarantine_alias = quarantine_alias.clone();
        fs::create_dir_all(quarantine_slot.join("debug")).unwrap();
        fs::write(quarantine_slot.join("debug/owned"), "quarantine").unwrap();
        drop(quarantine);

        let trusted = enter("trusted");
        let Target::Alias {
            alias: trusted_alias,
            build: trusted_build,
        } = &trusted
        else {
            panic!("a CI job builds behind its trust alias");
        };
        assert_ne!(quarantine_alias, *trusted_alias);
        assert_ne!(quarantine_slot, *trusted_build.path());
        assert_eq!(
            trusted_alias,
            &builds
                .path()
                .join(CacheTrust::Trusted.as_str())
                .join(consts::BUILD_ALIAS)
        );
        assert_eq!(
            trusted_build.path().parent(),
            Some(builds.path().join(CacheTrust::Trusted.as_str()).as_path())
        );
        assert!(!trusted_build.path().join("debug/owned").exists());
        assert_eq!(
            fs::read_to_string(old.join("debug/artifact")).unwrap(),
            "unscoped"
        );
        assert_eq!(
            fs::read_to_string(quarantine_slot.join("debug/owned")).unwrap(),
            "quarantine"
        );
        drop(trusted);

        let again = enter("quarantine");
        let Target::Alias { alias, build } = again else {
            panic!("a CI job builds behind its trust alias");
        };
        assert_eq!(alias, quarantine_alias);
        assert_eq!(build.path(), &quarantine_slot);
        assert_eq!(
            fs::read_to_string(quarantine_slot.join("debug/owned")).unwrap(),
            "quarantine"
        );
        assert!(
            quarantine_slot.starts_with(builds.path().join(CacheTrust::Quarantine.as_str())),
            "quarantine data stays in the quarantine directory"
        );
    }
}
