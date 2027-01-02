use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, bail};
use cargo_metadata::semver::Version;
use serde::Deserialize;

use crate::common::tools::ToolsConfig;

/// The git-cliff render of `CHANGELOG.md`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChangelogConfig {
    /// Workspace-relative git-cliff configuration.
    pub config: String,
    /// Workspace-relative file the render is written to.
    pub output: String,
    /// Release tag the rendered history starts after.
    pub base: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Section {
    range: String,
    tag: Option<String>,
}

/// Render the changelog at `head` and write it to the configured output.
///
/// # Errors
/// Returns an error if rendering fails or writing the output file fails.
pub fn write(
    root: &Path,
    cfg: &ChangelogConfig,
    tools: &ToolsConfig,
    version: Option<&str>,
) -> Result<()> {
    let text = render(root, cfg, tools, "HEAD", version, None)?;
    let output = root.join(&cfg.output);
    fs::write(&output, text).with_context(|| format!("writing {}", output.display()))
}

/// `CHANGELOG.md` at `head`: one git-cliff render per release range, joined
/// newest first. A release tag sits on the stamp commit outside branch
/// history. One range over branch history never meets it and folds releases
/// together. `version` names the commits after the last release tag as that
/// release.
///
/// # Errors
/// Returns an error if git tag inspection, version admission, or `git-cliff`
/// fails.
pub fn render(
    root: &Path,
    cfg: &ChangelogConfig,
    tools: &ToolsConfig,
    head: &str,
    version: Option<&str>,
    superseded: Option<&str>,
) -> Result<String> {
    let listing = git(
        root,
        tools,
        &["tag", "--list", "v[0-9]*", "--contains", &cfg.base],
    )?;
    let tags = release_tags(&listing, &cfg.base, superseded)?;
    if let Some(version) = version {
        admit(version, &cfg.base, &tags)?;
    }
    let mut sections = sections(&cfg.base, &tags, head, version);
    if version.is_none()
        && sections.len() > 1
        && git(root, tools, &["rev-list", "--count", &sections[0].range])? == "0"
    {
        sections.remove(0);
    }
    let count = sections.len();
    let mut out = String::new();
    for (index, section) in sections.iter().enumerate() {
        out.push_str(&cliff(
            root,
            cfg,
            tools,
            section,
            strip(index, count),
            superseded,
        )?);
    }
    Ok(out)
}

/// Prefix a semantic `version` with `v` to form its release tag name.
#[must_use]
pub fn tag_of(version: &str) -> String {
    format!("v{version}")
}

fn git_command(root: &Path, tools: &ToolsConfig) -> Command {
    let mut command = crate::common::git::command(root, tools);
    command
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    command
}

fn git(root: &Path, tools: &ToolsConfig, args: &[&str]) -> Result<String> {
    let output = git_command(root, tools).args(args).output()?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn release_tags(listing: &str, base: &str, superseded: Option<&str>) -> Result<Vec<String>> {
    let base_version = tag_version(base)?;
    let mut tags = Vec::new();
    for tag in listing.lines().map(str::trim).filter(|tag| !tag.is_empty()) {
        let version = tag_version(tag)?;
        if version > base_version && Some(tag) != superseded {
            tags.push((version, tag.to_string()));
        }
    }
    tags.sort();
    Ok(tags.into_iter().map(|(_, tag)| tag).collect())
}

fn tag_version(tag: &str) -> Result<Version> {
    let version = tag
        .strip_prefix('v')
        .with_context(|| format!("release tag {tag} does not start with v"))?;
    Version::parse(version).with_context(|| format!("release tag {tag} is not a semantic version"))
}

fn admit(version: &str, base: &str, tags: &[String]) -> Result<()> {
    let tag = tag_of(version);
    let last = tags.last().map_or(base, String::as_str);
    if tag_version(&tag)? <= tag_version(last)? {
        bail!("{tag} does not follow the last release tag {last}");
    }
    Ok(())
}

fn sections(base: &str, tags: &[String], head: &str, version: Option<&str>) -> Vec<Section> {
    let mut sections = Vec::with_capacity(tags.len() + 1);
    let mut previous = base;
    for tag in tags {
        sections.push(Section {
            range: format!("{previous}..{tag}"),
            tag: None,
        });
        previous = tag;
    }
    sections.push(Section {
        range: format!("{previous}..{head}"),
        tag: version.map(tag_of),
    });
    sections.reverse();
    sections
}

const fn strip(index: usize, count: usize) -> Option<&'static str> {
    match (index == 0, index + 1 == count) {
        (true, true) => None,
        (true, false) => Some("footer"),
        (false, true) => Some("header"),
        (false, false) => Some("all"),
    }
}

fn cliff(
    root: &Path,
    cfg: &ChangelogConfig,
    tools: &ToolsConfig,
    section: &Section,
    strip: Option<&str>,
    superseded: Option<&str>,
) -> Result<String> {
    let program = tools.program("git-cliff");
    let mut command = Command::new(program);
    command.current_dir(root).arg("--config").arg(&cfg.config);
    if let Some(tag) = superseded {
        command
            .arg("--ignore-tags")
            .arg(format!("^{}$", regex::escape(tag)));
    }
    if let Some(strip) = strip {
        command.args(["--strip", strip]);
    }
    if let Some(tag) = &section.tag {
        command.args(["--tag", tag]);
    }
    let output = command
        .arg(&section.range)
        .output()
        .with_context(|| format!("running {program} {}", section.range))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            section.range,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("git-cliff output was not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(range: &str, tag: Option<&str>) -> Section {
        Section {
            range: range.to_string(),
            tag: tag.map(str::to_string),
        }
    }

    #[test]
    fn release_tags_follow_the_base_in_version_order() {
        let listing = "v0.0.1-alpha4\nv0.0.1-alpha6\nv0.0.1-alpha5\nv0.0.1\n";

        let tags = release_tags(listing, "v0.0.1-alpha4", None).expect("release tags");

        assert_eq!(tags, ["v0.0.1-alpha5", "v0.0.1-alpha6", "v0.0.1"]);
    }

    #[test]
    fn a_release_tag_must_be_a_version() {
        let error =
            release_tags("v0.0.1-alpha5\nvnext\n", "v0.0.1-alpha4", None).expect_err("invalid tag");

        assert!(error.to_string().contains("vnext"), "{error}");
    }

    #[test]
    fn a_replacement_excludes_only_its_own_tag() -> Result<()> {
        let listing = "v1.0.0\nv1.0.1\nv1.0.2\n";
        let tags = release_tags(listing, "v1.0.0", Some("v1.0.2"))?;
        admit("1.0.2", "v1.0.0", &tags)?;
        assert_eq!(
            sections("v1.0.0", &tags, "source", Some("1.0.2")),
            [
                section("v1.0.1..source", Some("v1.0.2")),
                section("v1.0.0..v1.0.1", None),
            ]
        );
        let newer = release_tags(listing, "v1.0.0", Some("v1.0.1"))?;
        assert!(admit("1.0.1", "v1.0.0", &newer).is_err());
        Ok(())
    }

    #[test]
    fn every_release_range_renders_on_its_own() {
        let tags = ["v0.0.1-alpha5".to_string(), "v0.0.1-alpha6".to_string()];

        let sections = sections("v0.0.1-alpha4", &tags, "HEAD", Some("0.0.1-alpha7"));

        assert_eq!(
            sections,
            [
                section("v0.0.1-alpha6..HEAD", Some("v0.0.1-alpha7")),
                section("v0.0.1-alpha5..v0.0.1-alpha6", None),
                section("v0.0.1-alpha4..v0.0.1-alpha5", None),
            ]
        );
    }

    #[test]
    fn the_joined_renders_keep_one_header_and_one_footer() {
        assert_eq!(strip(0, 1), None);
        assert_eq!(
            (0..3).map(|index| strip(index, 3)).collect::<Vec<_>>(),
            [Some("footer"), Some("all"), Some("header")]
        );
    }

    #[test]
    fn a_named_release_follows_the_last_tag() {
        let tags = ["v0.0.1-alpha5".to_string()];

        assert!(admit("0.0.1-alpha6", "v0.0.1-alpha4", &tags).is_ok());
        assert!(admit("0.0.1-alpha5", "v0.0.1-alpha4", &tags).is_err());
        assert!(admit("0.0.1-alpha3", "v0.0.1-alpha4", &[]).is_err());
    }

    #[test]
    fn git_command_clears_inherited_repository_env() {
        let root = Path::new("/tmp/repo");
        let command = git_command(root, &ToolsConfig::default());
        let cleared: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();

        assert_eq!(command.get_current_dir(), Some(root));
        for variable in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
            assert!(
                cleared.iter().any(|key| key == variable),
                "missing env_remove for {variable}: {cleared:?}"
            );
        }
    }
}
