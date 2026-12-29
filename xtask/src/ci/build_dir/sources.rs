use std::{ffi::OsString, path::Path};

use anyhow::Result;

use super::{Claim, TREE};
use crate::{ci::environment::ci_in, consts};

pub(crate) fn claim(checkout: &Path, dir: &Path) -> Result<Claim> {
    TREE.claim(checkout, dir)
}

pub(crate) fn invalidate_settled_record(dir: &Path) -> Result<()> {
    TREE.invalidate_settled_record(dir)
}

pub(crate) fn snapshot_provenance(checkout: &Path, dir: &Path, destination: &Path) -> Result<bool> {
    TREE.snapshot_provenance(checkout, dir, destination)
}

pub(crate) fn claim_beside_alias(
    checkout: &Path,
    dir: &Path,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<Claim>> {
    let beside = dir
        .parent()
        .is_some_and(|root| root.join(consts::BUILD_ALIAS).is_symlink());
    if !(beside && ci_in(var)) {
        return Ok(None);
    }
    claim(checkout, dir).map(Some)
}

#[cfg(test)]
mod tests {
    use std::{fs, mem::ManuallyDrop, path::Path, time::SystemTime};

    use super::*;
    use crate::{
        ci::build_dir::fixture::{cargo_build, git_checkout},
        consts,
    };

    fn set_mtime(path: &Path, at: SystemTime) {
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(at)).unwrap();
    }

    fn mtime(path: &Path) -> SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    fn probe_manifest() -> (&'static str, &'static str) {
        const PROBE_MANIFEST: &str =
            "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n";
        ("Cargo.toml", PROBE_MANIFEST)
    }

    fn compiles(checkout: &Path, dir: &Path) -> bool {
        let output = cargo_build(checkout, dir);
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            line.contains("\"reason\":\"compiler-artifact\"") && line.contains("\"fresh\":false")
        })
    }

    #[test]
    fn cargo_reuses_what_the_directory_built_from_the_same_content() {
        let checkout = git_checkout(&[probe_manifest(), ("src/lib.rs", "pub fn probe() {}\n")]);
        let dir = tempfile::tempdir().unwrap();
        let lib = checkout.path().join("src/lib.rs");
        {
            let _claim = claim(checkout.path(), dir.path()).unwrap();
            assert!(
                compiles(checkout.path(), dir.path()),
                "a first build compiles"
            );
        }
        set_mtime(&lib, SystemTime::now() + consts::DAY);

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(
            !compiles(checkout.path(), dir.path()),
            "content the directory built from is not built again"
        );
    }

    #[test]
    fn cargo_reuses_a_build_script_whose_directory_holds_what_it_built_from() {
        let checkout = git_checkout(&[
            probe_manifest(),
            (
                "build.rs",
                "fn main() { println!(\"cargo::rerun-if-changed=assets\"); }\n",
            ),
            ("src/lib.rs", "pub fn probe() {}\n"),
            ("assets/skin/dark.ron", "()\n"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let skin = checkout.path().join("assets/skin");
        let dark = skin.join("dark.ron");
        {
            let _claim = claim(checkout.path(), dir.path()).unwrap();
            assert!(
                compiles(checkout.path(), dir.path()),
                "a first build compiles"
            );
        }
        fs::remove_file(&dark).unwrap();
        fs::write(&dark, "()\n").unwrap();
        let rewritten = SystemTime::now() + consts::DAY;
        for path in [checkout.path().join("assets"), skin, dark] {
            set_mtime(&path, rewritten);
        }

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(
            !compiles(checkout.path(), dir.path()),
            "a directory holding what the build read does not run its build script again"
        );
    }

    #[test]
    fn a_directory_a_built_file_left_is_stamped_when_it_is_claimed() {
        let checkout = git_checkout(&[("assets/kept.ron", "same"), ("assets/gone.ron", "old")]);
        let dir = tempfile::tempdir().unwrap();
        let assets = checkout.path().join("assets");
        drop(claim(checkout.path(), dir.path()).unwrap());
        fs::remove_file(assets.join("gone.ron")).unwrap();
        set_mtime(&assets, SystemTime::UNIX_EPOCH + consts::DAY);
        let claimed = SystemTime::now();

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(mtime(&assets) >= claimed);
        assert!(mtime(&assets.join("kept.ron")) < claimed);
    }

    #[test]
    fn a_claim_gives_content_the_directory_built_from_its_stamp_back() {
        let checkout = git_checkout(&[("kept.rs", "same"), ("changed.rs", "before")]);
        let dir = tempfile::tempdir().unwrap();
        let kept = checkout.path().join("kept.rs");
        let changed = checkout.path().join("changed.rs");
        let first = claim(checkout.path(), dir.path()).unwrap();
        let built_from = mtime(&kept);
        drop(first);
        let rewritten = built_from + consts::DAY;
        fs::write(&changed, "after").unwrap();
        set_mtime(&kept, rewritten);
        set_mtime(&changed, rewritten);
        let claimed = SystemTime::now();

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert_eq!(mtime(&kept), built_from);
        assert!(
            (claimed..rewritten).contains(&mtime(&changed)),
            "other content is stamped when it is claimed"
        );
    }

    #[test]
    fn a_settled_claim_gives_the_checkout_its_mtimes_back() {
        let checkout = git_checkout(&[("src/kept.rs", "same"), ("written.rs", "before")]);
        let dir = tempfile::tempdir().unwrap();
        let src = checkout.path().join("src");
        let kept = src.join("kept.rs");
        let written = checkout.path().join("written.rs");
        drop(claim(checkout.path(), dir.path()).unwrap());
        let git_wrote = mtime(&kept) + consts::DAY;
        for path in [&src, &kept, &written] {
            set_mtime(path, git_wrote);
        }
        let job = claim(checkout.path(), dir.path()).unwrap();
        assert_ne!(
            (mtime(&kept), mtime(&src)),
            (git_wrote, git_wrote),
            "the claim gives built content and its directory their stamp"
        );
        fs::write(&written, "after").unwrap();
        let job_wrote = mtime(&written);

        drop(job);

        assert_eq!(mtime(&kept), git_wrote);
        assert_eq!(mtime(&src), git_wrote);
        assert_eq!(mtime(&written), job_wrote);
    }

    #[test]
    fn a_file_written_during_the_job_is_stamped_at_the_next_claim() {
        let checkout = git_checkout(&[("lib.rs", "one")]);
        let dir = tempfile::tempdir().unwrap();
        let file = checkout.path().join("lib.rs");
        let job = claim(checkout.path(), dir.path()).unwrap();
        fs::write(&file, "two").unwrap();
        fs::write(&file, "one").unwrap();
        set_mtime(&file, mtime(&file) + consts::DAY);
        drop(job);
        set_mtime(&file, SystemTime::UNIX_EPOCH + consts::DAY);
        let claimed = SystemTime::now();

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(mtime(&file) >= claimed);
    }

    #[test]
    fn after_a_claim_no_job_settled_every_file_is_stamped() {
        let checkout = git_checkout(&[("lib.rs", "one")]);
        let dir = tempfile::tempdir().unwrap();
        let file = checkout.path().join("lib.rs");
        let _died = ManuallyDrop::new(claim(checkout.path(), dir.path()).unwrap());
        set_mtime(&file, SystemTime::UNIX_EPOCH + consts::DAY);
        let claimed = SystemTime::now();

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(mtime(&file) >= claimed);
    }

    #[test]
    fn after_a_build_the_record_did_not_see_every_file_is_stamped() {
        let checkout = git_checkout(&[("lib.rs", "one")]);
        let dir = tempfile::tempdir().unwrap();
        let file = checkout.path().join("lib.rs");
        drop(claim(checkout.path(), dir.path()).unwrap());
        let unit = dir.path().join("debug/.fingerprint/lib-0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("lib-lib"), "0123456789abcdef").unwrap();
        set_mtime(&unit.join("lib-lib"), SystemTime::now() + consts::DAY);
        set_mtime(&file, SystemTime::UNIX_EPOCH + consts::DAY);
        let claimed = SystemTime::now();

        let _claim = claim(checkout.path(), dir.path()).unwrap();

        assert!(mtime(&file) >= claimed);
    }

    #[cfg(unix)]
    #[test]
    fn only_a_ci_build_directory_beside_the_alias_claims() {
        let checkout = git_checkout(&[("lib.rs", "one")]);
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("network");
        let ci = |name: &str| (name == "CI").then(|| OsString::from("true"));
        let elsewhere = |_: &str| None;

        assert!(
            claim_beside_alias(checkout.path(), &dir, &ci)
                .unwrap()
                .is_none(),
            "no alias beside it"
        );
        std::os::unix::fs::symlink("lint", root.path().join(consts::BUILD_ALIAS)).unwrap();
        assert!(
            claim_beside_alias(checkout.path(), &dir, &elsewhere)
                .unwrap()
                .is_none(),
            "outside a CI job"
        );
        assert!(
            claim_beside_alias(checkout.path(), &dir.join("flash-off"), &ci)
                .unwrap()
                .is_none(),
            "nested in a build directory, whose own claim covers it"
        );
        assert!(
            claim_beside_alias(checkout.path(), &dir, &ci)
                .unwrap()
                .is_some()
        );
    }
}
