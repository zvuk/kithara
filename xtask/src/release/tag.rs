use std::{collections::BTreeMap, fmt::Write as _, path::Path};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::{changelog, common::tools::ToolsConfig};

use super::{
    artifact::sha256,
    coherence,
    git::{Remote, command, committer, git, output, token},
    github, gitlab,
};
use crate::{ci::process::Process, config::ReleaseConfig, digest::is_sha256_hex};

pub(super) fn tag_of(version: &str) -> String {
    format!("v{version}")
}

pub(super) fn validate_version(version: &str) -> Result<()> {
    let ok = regex::Regex::new(r"^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$")
        .context("compile version regex")?
        .is_match(version);
    if !ok {
        bail!("invalid version {version:?}; expected e.g. 0.0.2 or 0.0.2-alpha1 (no v prefix)");
    }
    Ok(())
}

/// Tags a stamped commit on `source`; replaces another build's tag only if
/// `registered` is empty (crates.io publishes are final).
pub(super) fn ensure(
    cfg: &ReleaseConfig,
    tools: &ToolsConfig,
    root: &Path,
    source: &str,
    version: &str,
    artifacts: &Path,
    registered: impl FnOnce() -> Result<Vec<String>>,
) -> Result<String> {
    let original =
        coherence::check_manifests(cfg, version, |path| read_source(root, source, path))?;
    coherence::check_archives(
        &Process::new(root, BTreeMap::new()),
        tools.program("unzip"),
        artifacts,
        version,
    )?;
    let tag = tag_of(version);
    let checksum = sha256(&artifacts.join(&cfg.core_asset))?;
    let stamped = stamp_manifest(&original, version, &checksum)?;
    let remotes = [
        Remote::github(&cfg.github_repo, Some(&token("GH_TOKEN")?))?,
        Remote::gitlab(
            &cfg.gitlab_host,
            &cfg.gitlab_project,
            &token("GITLAB_TOKEN")?,
        ),
    ];
    remotes[0].fetch_tags(root)?;

    let mut found = Vec::with_capacity(remotes.len());
    for remote in &remotes {
        let listing = output(
            remote.git(root)?.args([
                "ls-remote",
                &remote.url,
                &format!("refs/tags/{tag}"),
                &format!("refs/tags/{tag}^{{}}"),
            ]),
            None,
        )?;
        found.push(tag_commit(&listing, &tag));
    }

    let prepare =
        |superseded: Option<&str>| stamp(cfg, tools, root, source, version, &stamped, superseded);
    let commit = match agreed(&tag, &remotes, &found)? {
        Some(commit) => {
            for (remote, at) in remotes.iter().zip(&found) {
                if at.is_some() && !present(root, &commit) {
                    output(
                        remote.git(root)?.args([
                            "fetch",
                            "--no-tags",
                            &remote.url,
                            &format!("+refs/tags/{tag}:refs/tags/{tag}"),
                        ]),
                        None,
                    )?;
                }
            }
            let parents = git(root, &["rev-list", "--parents", "-n", "1", &commit])?;
            let manifest = read_source(root, &commit, &cfg.manifest)?;
            let matched = stamp_matches(&parents, &manifest, source, version, &checksum);
            match existing_tag(&tag, matched, registered)? {
                Existing::Reuse => {
                    coherence::check_manifests(cfg, version, |path| {
                        read_source(root, &commit, path)
                    })?;
                    tracing::info!(tag, source, "reusing release tag");
                    commit
                }
                Existing::Replace => {
                    let replacement = prepare(Some(&tag))?;
                    retract(cfg, root, &remotes, &mut found, &tag)?;
                    replacement
                }
            }
        }
        None => prepare(None)?,
    };

    for (remote, at) in remotes.iter().zip(&found) {
        if at.is_none() {
            println!("[tag] pushing {tag} to {}...", remote.name);
            output(
                remote
                    .git(root)?
                    .args(["push", &remote.url, &format!("{commit}:refs/tags/{tag}")]),
                None,
            )?;
        }
    }
    Ok(commit)
}

#[derive(Debug, PartialEq, Eq)]
enum Existing {
    Reuse,
    Replace,
}

fn existing_tag(
    tag: &str,
    matched: Result<()>,
    registered: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Existing> {
    let Err(mismatch) = matched else {
        return Ok(Existing::Reuse);
    };
    let held = registered()?;
    if !held.is_empty() {
        return Err(mismatch.context(format!(
            "{tag} belongs to another build, and crates.io already holds {}; that release is final",
            held.join(", ")
        )));
    }
    println!("[tag] {tag} belongs to another build ({mismatch:#}); replacing it");
    Ok(Existing::Replace)
}

fn retract(
    cfg: &ReleaseConfig,
    root: &Path,
    remotes: &[Remote],
    found: &mut [Option<String>],
    tag: &str,
) -> Result<()> {
    github::retract(&cfg.github_repo, tag)?;
    gitlab::retract(cfg, tag)?;
    for (remote, at) in remotes.iter().zip(found.iter_mut()) {
        if at.take().is_some() {
            println!("[tag] removing {tag} from {}...", remote.name);
            output(
                remote
                    .git(root)?
                    .args(["push", &remote.url, &format!(":refs/tags/{tag}")]),
                None,
            )?;
        }
    }
    git(root, &["update-ref", "-d", &format!("refs/tags/{tag}")]).map(drop)
}

fn read_source(root: &Path, revision: &str, path: &str) -> Result<String> {
    output(
        command(root)?.args(["show", &format!("{revision}:{path}")]),
        None,
    )
    .with_context(|| format!("reading {revision}:{path}"))
}

/// Builds the tagged commit from git objects so the shared checkout stays intact.
fn stamp(
    cfg: &ReleaseConfig,
    tools: &ToolsConfig,
    root: &Path,
    source: &str,
    version: &str,
    manifest: &str,
    superseded: Option<&str>,
) -> Result<String> {
    let changelog = changelog::render(
        root,
        &cfg.changelog,
        tools,
        source,
        Some(version),
        superseded,
    )?;
    coherence::check_changelog(&changelog, version)?;

    let index = tempfile::tempdir().context("creating a scratch index directory")?;
    let index = index.path().join("index");
    let indexed = |args: &[&str]| {
        output(
            command(root)?.env("GIT_INDEX_FILE", &index).args(args),
            None,
        )
        .map(|text| text.trim().to_string())
    };
    indexed(&["read-tree", source])?;
    for (path, text) in [
        (&cfg.manifest, manifest),
        (&cfg.changelog.output, changelog.as_str()),
    ] {
        let blob = output(
            command(root)?.args(["hash-object", "-w", "--stdin"]),
            Some(text.as_bytes()),
        )?;
        indexed(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{},{path}", blob.trim()),
        ])?;
    }
    let tree = indexed(&["write-tree"])?;
    let commit = output(
        committer(root)?.args([
            "commit-tree",
            &tree,
            "-p",
            source,
            "-m",
            &format!("chore(release): {version}"),
        ]),
        None,
    )?;
    let commit = commit.trim().to_string();
    tracing::info!(version, commit, "stamped release manifest and changelog");
    Ok(commit)
}

fn present(root: &Path, commit: &str) -> bool {
    git(root, &["cat-file", "-e", &format!("{commit}^{{commit}}")]).is_ok()
}

fn tag_commit(listing: &str, tag: &str) -> Option<String> {
    let direct = format!("refs/tags/{tag}");
    let peeled = format!("{direct}^{{}}");
    let lookup = |reference: &str| {
        listing.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name.trim() == reference).then(|| sha.trim().to_string())
        })
    };
    lookup(&peeled).or_else(|| lookup(&direct))
}

fn agreed(tag: &str, remotes: &[Remote], found: &[Option<String>]) -> Result<Option<String>> {
    let mut commits = remotes
        .iter()
        .zip(found)
        .filter_map(|(remote, commit)| Some((remote.name, commit.as_deref()?)));
    let Some((_, first)) = commits.next() else {
        return Ok(None);
    };
    let mut listed = String::new();
    let mut disagree = false;
    for (name, commit) in remotes.iter().map(|remote| remote.name).zip(found) {
        let commit = commit.as_deref().unwrap_or("nothing");
        disagree |= commit != first && commit != "nothing";
        let _ = write!(listed, " {name}={commit}");
    }
    if disagree {
        bail!("{tag} names different commits:{listed}");
    }
    Ok(Some(first.to_string()))
}

fn stamp_matches(
    parents: &str,
    manifest: &str,
    source: &str,
    version: &str,
    checksum: &str,
) -> Result<()> {
    let parents: Vec<_> = parents.split_whitespace().skip(1).collect();
    if parents != [source] {
        bail!("its commit has parents {parents:?}, the release built {source}");
    }
    let (found_version, found_checksum) = manifest_stamp(manifest)?;
    for (key, found, expected) in [
        ("version", found_version, version),
        ("checksum", found_checksum, checksum),
    ] {
        if found != expected {
            bail!("its manifest has {key} {found}, the release has {expected}");
        }
    }
    Ok(())
}

fn stamp_manifest(manifest: &str, version: &str, checksum: &str) -> Result<String> {
    manifest_field(manifest, "version")?;
    manifest_field(manifest, "checksum")?;
    validate_checksum(checksum)?;
    let mut out = String::with_capacity(manifest.len());
    for line in manifest.split_inclusive('\n') {
        if line.starts_with("let version = ") {
            writeln!(out, "let version = \"{version}\"")?;
        } else if line.starts_with("let checksum = ") {
            writeln!(out, "let checksum = \"{checksum}\"")?;
        } else {
            out.push_str(line);
        }
    }
    Ok(out)
}

pub(super) fn manifest_stamp(manifest: &str) -> Result<(&str, &str)> {
    let version = manifest_field(manifest, "version")?;
    let checksum = manifest_field(manifest, "checksum")?;
    validate_checksum(checksum)?;
    Ok((version, checksum))
}

fn validate_checksum(checksum: &str) -> Result<()> {
    ensure!(
        is_sha256_hex(checksum),
        "invalid Package.swift SHA-256 checksum"
    );
    Ok(())
}

fn manifest_field<'a>(manifest: &'a str, key: &str) -> Result<&'a str> {
    let declaration = format!("let {key}");
    let mut fields = manifest.lines().filter(|line| {
        line.trim_start()
            .split_once('=')
            .is_some_and(|(name, _)| name.trim_end() == declaration)
    });
    let line = fields
        .next()
        .with_context(|| format!("Package.swift is missing `{declaration}`"))?;
    ensure!(
        fields.next().is_none(),
        "duplicate `{declaration}` in Package.swift"
    );
    line.strip_prefix(&format!("{declaration} = \""))
        .and_then(|value| value.strip_suffix('"'))
        .filter(|value| !value.is_empty() && !value.contains('"'))
        .with_context(|| format!("invalid `{declaration}` in Package.swift"))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod consts {
        pub(super) const MANIFEST_SAMPLE: &str =
            "// header\nlet version = \"0.0.1-alpha3\"\nlet checksum = \"abc\"\nlet other = 1\n";
    }

    fn remotes() -> [Remote; 2] {
        [
            Remote::github("zvuk/kithara", None).unwrap(),
            Remote::gitlab("gitlab.example", "group/kithara", "token"),
        ]
    }

    #[test]
    fn stamp_replaces_version_and_checksum() {
        let checksum = "ab".repeat(32);
        let out = stamp_manifest(consts::MANIFEST_SAMPLE, "0.0.2", &checksum).expect("stamp");
        stamp_matches("tag src", &out, "src", "0.0.2", &checksum).expect("matching stamp");
        assert!(out.contains("// header\n"));
        assert!(out.contains("let other = 1\n"));
    }

    #[test]
    fn stamp_rejects_ambiguous_fields_and_invalid_checksums() {
        let sample = consts::MANIFEST_SAMPLE;
        let checksum = "ab".repeat(32);
        for field in ["let version = \"0.0.3\"", " let checksum = \"another\""] {
            let duplicate = format!("{sample}{field}\n");
            assert!(stamp_manifest(&duplicate, "0.0.2", &checksum).is_err());
        }
        let computed = sample.replace("\"abc\"", "getChecksum()");
        assert!(stamp_manifest(&computed, "0.0.2", &checksum).is_err());
        assert!(stamp_manifest(sample, "0.0.2", "deadbeef").is_err());
        assert!(stamp_manifest(sample, "0.0.2", &"xx".repeat(32)).is_err());
    }

    #[test]
    fn stamp_rejects_manifest_without_fields() {
        let err = stamp_manifest("let other = 1\n", "0.0.2", "deadbeef").unwrap_err();
        assert!(err.to_string().contains("missing"), "{err}");
    }

    #[test]
    fn manifest_field_reads_values() {
        assert_eq!(
            manifest_field(consts::MANIFEST_SAMPLE, "version").unwrap(),
            "0.0.1-alpha3"
        );
        assert_eq!(
            manifest_field(consts::MANIFEST_SAMPLE, "checksum").unwrap(),
            "abc"
        );
        assert!(manifest_field(consts::MANIFEST_SAMPLE, "missing").is_err());
    }

    #[test]
    fn version_validation() {
        assert!(validate_version("0.0.2").is_ok());
        assert!(validate_version("1.2.3-alpha1").is_ok());
        assert!(validate_version("v0.0.2").is_err());
        assert!(validate_version("0.0").is_err());
        assert!(validate_version("0.0.2 ; rm -rf").is_err());
    }

    #[test]
    fn an_annotated_tag_names_the_commit_under_it() {
        let listing = "aaa\trefs/tags/v0.0.2\nccc\trefs/tags/v0.0.2^{}\n";

        assert_eq!(tag_commit(listing, "v0.0.2").as_deref(), Some("ccc"));
        assert_eq!(
            tag_commit("ccc\trefs/tags/v0.0.2\n", "v0.0.2").as_deref(),
            Some("ccc")
        );
        assert_eq!(tag_commit("", "v0.0.2"), None);
        assert_eq!(tag_commit("aaa\trefs/tags/v0.0.20\n", "v0.0.2"), None);
    }

    #[test]
    fn a_tag_of_this_build_is_reused_without_asking_the_registry() {
        let existing = existing_tag("v0.0.2", Ok(()), || panic!("registry consulted")).unwrap();

        assert_eq!(existing, Existing::Reuse);
    }

    #[test]
    fn a_tag_of_another_build_is_replaced_while_no_crate_is_published() {
        let existing =
            existing_tag("v0.0.2", Err(anyhow::anyhow!("other build")), || Ok(vec![])).unwrap();

        assert_eq!(existing, Existing::Replace);
    }

    #[test]
    fn a_tag_of_another_build_is_final_once_a_crate_is_published() {
        let error = existing_tag("v0.0.2", Err(anyhow::anyhow!("other build")), || {
            Ok(vec!["kithara-derive".to_string()])
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("kithara-derive"), "{error:#}");
    }

    #[test]
    fn a_tag_on_one_remote_is_pushed_to_the_other() {
        let remotes = remotes();

        assert_eq!(agreed("v0.0.2", &remotes, &[None, None]).unwrap(), None);
        assert_eq!(
            agreed("v0.0.2", &remotes, &[None, Some("ccc".into())])
                .unwrap()
                .as_deref(),
            Some("ccc")
        );
    }

    #[test]
    fn remotes_that_tag_different_commits_stop_the_release() {
        let error = agreed(
            "v0.0.2",
            &remotes(),
            &[Some("aaa".into()), Some("ccc".into())],
        )
        .unwrap_err();

        assert!(error.to_string().contains("github=aaa"), "{error}");
        assert!(error.to_string().contains("gitlab=ccc"), "{error}");
    }

    #[test]
    fn a_tag_stamps_only_the_build_it_was_made_for() -> Result<()> {
        let checksum = "ab".repeat(32);
        let manifest = stamp_manifest(consts::MANIFEST_SAMPLE, "0.0.2", &checksum)?;
        stamp_matches("tag src\n", &manifest, "src", "0.0.2", &checksum)?;
        for parents in ["tag other\n", "tag src extra\n"] {
            assert!(stamp_matches(parents, &manifest, "src", "0.0.2", &checksum).is_err());
        }
        assert!(stamp_matches("tag src", &manifest, "src", "0.0.3", &checksum).is_err());
        let error = stamp_matches("tag src", &manifest, "src", "0.0.2", &"cd".repeat(32))
            .expect_err("wrong archive");
        assert!(error.to_string().contains(&checksum), "{error}");
        Ok(())
    }
}
