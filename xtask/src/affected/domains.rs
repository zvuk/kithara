use std::collections::{BTreeMap, BTreeSet};

use glob::Pattern;
use serde::{Deserialize, Serialize};

use crate::consts;

/// Evidence for preserving a head's verified result across a base advance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DisjointCheck {
    pub(crate) domains_disjoint: bool,
    pub(crate) merge_tree: Option<String>,
}

impl DisjointCheck {
    pub(crate) fn classification(&self) -> &'static str {
        if self.domains_disjoint && self.merge_tree.is_some() {
            "LOW_RISK_DISJOINT"
        } else {
            "RERUN_REQUIRED"
        }
    }
}

fn covers(entry: &str, path: &str) -> bool {
    entry
        .strip_suffix('/')
        .map_or(path == entry, |dir| path.starts_with(entry) || path == dir)
}

fn is_global_ci_input(path: &str, tooling_paths: &[Pattern]) -> bool {
    consts::GLOBAL_CI_INPUTS
        .iter()
        .any(|entry| covers(entry, path))
        || tooling_paths.iter().any(|pattern| pattern.matches(path))
}

/// A workspace member as `cargo metadata` describes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Member {
    pub(crate) name: String,
    /// The manifest directory, relative to the workspace root.
    pub(crate) dir: String,
    /// Every package it depends on, in any role.
    pub(crate) dependencies: Vec<String>,
}

/// Whether what moved on the default branch reaches what a pull request
/// changed. `members` describe the default branch. Each side's paths map to
/// the member whose manifest directory holds them, and each set grows by every
/// member that depends on it, directly or not; the move reaches the pull
/// request when the two sets meet.
///
/// CI configuration, configured tooling and workspace-wide inputs reach
/// everything on either side. Manifests may change graph edges. Main moves
/// through `kithara-stream` or `kithara-signal` reach everything as shared type owners.
/// Shared files intersect even outside members; other non-member paths reach nothing.
pub(crate) fn reaches(
    main_changed: &[String],
    pr_changed: &[String],
    members: &[Member],
    tooling_paths: &[Pattern],
) -> bool {
    let input = |path: &str| {
        consts::WORKSPACE_INPUTS
            .iter()
            .any(|entry| covers(entry, path))
    };
    if main_changed.iter().any(|path| pr_changed.contains(path)) {
        return true;
    }
    let mut main = BTreeSet::new();
    for path in main_changed {
        if input(path)
            || path.rsplit('/').next() == Some(consts::CARGO_MANIFEST)
            || is_global_ci_input(path, tooling_paths)
            || owner(path, members)
                .is_some_and(|name| matches!(name, "kithara-stream" | "kithara-signal"))
        {
            return true;
        }
        main.extend(owner(path, members));
    }
    let mut pr = BTreeSet::new();
    for path in pr_changed {
        if input(path)
            || path.rsplit('/').next() == Some(consts::CARGO_MANIFEST)
            || is_global_ci_input(path, tooling_paths)
        {
            return true;
        }
        pr.extend(owner(path, members));
    }
    let dependents = dependents(members);
    !close(main, &dependents).is_disjoint(&close(pr, &dependents))
}

/// The member whose manifest directory is the deepest one holding `path`.
fn owner<'a>(path: &str, members: &'a [Member]) -> Option<&'a str> {
    members
        .iter()
        .filter(|member| {
            member.dir.is_empty()
                || path
                    .strip_prefix(member.dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|member| member.dir.len())
        .map(|member| member.name.as_str())
}

/// For every member, the members that depend on it.
fn dependents(members: &[Member]) -> BTreeMap<&str, Vec<&str>> {
    let names: BTreeSet<&str> = members.iter().map(|member| member.name.as_str()).collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for member in members {
        for dependency in &member.dependencies {
            if let Some(name) = names.get(dependency.as_str()) {
                dependents.entry(name).or_default().push(&member.name);
            }
        }
    }
    dependents
}

fn close<'a>(
    seeds: BTreeSet<&'a str>,
    dependents: &BTreeMap<&str, Vec<&'a str>>,
) -> BTreeSet<&'a str> {
    let mut reached = seeds.clone();
    let mut pending: Vec<&str> = seeds.into_iter().collect();
    while let Some(name) = pending.pop() {
        for dependent in dependents.get(name).into_iter().flatten() {
            if reached.insert(dependent) {
                pending.push(dependent);
            }
        }
    }
    reached
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, dir: &str, dependencies: &[&str]) -> Member {
        Member {
            name: name.to_owned(),
            dir: dir.to_owned(),
            dependencies: dependencies.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn workspace() -> Vec<Member> {
        vec![
            member("kithara-net", "crates/kithara-net", &["url"]),
            member("kithara-stream", "crates/kithara-stream", &["kithara-net"]),
            member("kithara-audio", "crates/kithara-audio", &["kithara-stream"]),
            member("kithara-ui", "crates/kithara-ui", &[]),
        ]
    }

    fn paths(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    #[test]
    fn shared_inputs_and_file_overlap_always_reach_the_pull_request() {
        for path in [
            "Cargo.lock",
            "Cargo.toml",
            ".config/ci-pins.toml",
            "crates/kithara-stream/src/lib.rs",
            "crates/kithara-signal/src/lib.rs",
            "xtask/src/affected/command.rs",
        ] {
            let mut members = workspace();
            members.push(member("kithara-signal", "crates/kithara-signal", &[]));
            assert!(
                reaches(&paths(&[path]), &paths(&["CHANGELOG.md"]), &members, &[]),
                "{path}"
            );
        }
        assert!(reaches(
            &paths(&["README.md"]),
            &paths(&["README.md"]),
            &workspace(),
            &[]
        ));
    }

    #[test]
    fn unrelated_members_do_not_meet() {
        assert!(!reaches(
            &paths(&["crates/kithara-ui/src/lib.rs", "docs/README.md"]),
            &paths(&["crates/kithara-audio/src/lib.rs", "README.md"]),
            &workspace(),
            &[],
        ));
    }

    #[test]
    fn a_move_reaches_a_pull_request_through_a_reverse_dependency() {
        let pr = paths(&["crates/kithara-audio/src/lib.rs"]);
        assert!(reaches(
            &paths(&["crates/kithara-net/src/http.rs"]),
            &pr,
            &workspace(),
            &[],
        ));
        assert!(
            !reaches(
                &pr,
                &paths(&["crates/kithara-net/src/http.rs"]),
                &[
                    member("kithara-net", "crates/kithara-net", &[]),
                    member("kithara-audio", "crates/kithara-audio", &[]),
                ],
                &[],
            ),
            "without the dependency the two members do not meet"
        );
    }

    #[test]
    fn a_ci_or_workspace_input_in_the_move_reaches_everything() {
        let tooling_paths = [
            Pattern::new("tools/ci/**").unwrap(),
            Pattern::new("tools/ci-*/**").unwrap(),
        ];
        for moved in [
            ".gitlab/ci/apple.yml",
            "xtask/src/main.rs",
            "tools/ci-runner/src/lib.rs",
            "Cargo.lock",
            ".cargo/config.toml",
            "deny.toml",
        ] {
            assert!(
                reaches(
                    &paths(&[moved]),
                    &paths(&["crates/kithara-ui/src/lib.rs"]),
                    &workspace(),
                    &tooling_paths,
                ),
                "{moved}"
            );
        }
    }

    #[test]
    fn configured_project_tooling_paths_reach_all_pull_requests() {
        let text =
            std::fs::read_to_string(crate::testing::workspace::root().join(".config/xtask.toml"))
                .unwrap();
        let project: kithara_devtools::common::project::ProjectConfig =
            toml::from_str(&text).unwrap();
        let tooling_paths = project
            .lint_exclude
            .tooling_paths
            .iter()
            .map(|glob| Pattern::new(glob).unwrap())
            .collect::<Vec<_>>();
        assert!(!tooling_paths.is_empty());
        assert!(reaches(
            &paths(&["crates/kithara-devtools-test/src/lib.rs"]),
            &paths(&["crates/kithara-ui/src/lib.rs"]),
            &workspace(),
            &tooling_paths,
        ));
    }

    /// A manifest the pull request changes may add an edge the default
    /// branch's members do not know, or a member they do not have.
    #[test]
    fn a_manifest_or_a_lockfile_in_the_pull_request_reaches_everything() {
        for changed in [
            "crates/kithara-ui/Cargo.toml",
            "crates/kithara-new/Cargo.toml",
            "Cargo.lock",
        ] {
            assert!(
                reaches(
                    &paths(&["crates/kithara-net/src/http.rs"]),
                    &paths(&[changed]),
                    &workspace(),
                    &[],
                ),
                "{changed}"
            );
        }
    }

    #[test]
    fn a_path_is_owned_by_the_deepest_manifest_directory() {
        let members = vec![
            member("kithara", "", &[]),
            member("kithara-net", "crates/kithara-net", &[]),
            member("kithara-net-tests", "crates/kithara-net/tests", &[]),
        ];

        assert_eq!(
            owner("crates/kithara-net/tests/a.rs", &members),
            Some("kithara-net-tests")
        );
        assert_eq!(
            owner("crates/kithara-net/src/a.rs", &members),
            Some("kithara-net")
        );
        assert_eq!(owner("crates/kithara-netx/a.rs", &members), Some("kithara"));
    }

    #[test]
    fn a_pull_request_global_ci_or_tooling_input_reaches_an_unrelated_product() {
        let tooling_paths = [Pattern::new("hooks/local/**").unwrap()];
        let main = paths(&["crates/kithara-ui/src/lib.rs"]);
        for changed in [
            ".config/ci-pins.toml",
            ".gitlab-ci.yml",
            "justfile",
            "clippy.toml",
            "deny.toml",
            "rustfmt.toml",
            "sgconfig.yml",
            "xtask/src/affected/domains.rs",
            "hooks/local/pre-commit.sh",
        ] {
            assert!(
                reaches(&main, &paths(&[changed]), &workspace(), &tooling_paths),
                "{changed}"
            );
        }
    }

    #[test]
    fn a_github_workflow_reaches_an_unrelated_product_on_either_side() {
        for (main, pull) in [
            (".github/workflows/ci.yml", "crates/kithara-ui/src/lib.rs"),
            (
                "crates/kithara-audio/src/lib.rs",
                ".github/workflows/lane.yml",
            ),
        ] {
            assert!(
                reaches(&paths(&[main]), &paths(&[pull]), &workspace(), &[]),
                "{main} {pull}"
            );
        }
    }
}
