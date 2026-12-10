use std::{
    collections::BTreeMap,
    env,
    env::consts::{ARCH, OS},
    path::Path,
    process::Command,
};

use anyhow::{Context, Result};
use clap::ValueEnum;
use kithara_devtools::{
    common::project::{ProjectConfig, TestRunner},
    test::Configuration,
};
use kithara_test_args::discovery::test_targets_for_platform;
use serde::{Deserialize, Serialize};
use toml::Value;

use crate::{
    ci::{PipelineKind, declared_arg, declared_vars, process::Process, required_pin},
    config::{CiLaneConfig, CiProjectConfig},
    consts,
};

#[derive(Clone)]
pub(super) struct Entry {
    pub(super) name: String,
    pub(super) runner: Invocation,
    pub(super) test: Option<Configuration>,
    pub(super) native_graph_reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Invocation {
    pub(super) program: String,
    pub(super) args: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
    pub(super) cwd: String,
}

impl Invocation {
    pub(super) fn from_command(command: &Command) -> Self {
        Self {
            program: command.get_program().to_string_lossy().into_owned(),
            args: command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
            env: command
                .get_envs()
                .filter_map(|(key, value)| {
                    Some((
                        key.to_string_lossy().into_owned(),
                        value?.to_string_lossy().into_owned(),
                    ))
                })
                .collect(),
            cwd: command
                .get_current_dir()
                .map_or_else(String::new, |path| path.display().to_string()),
        }
    }

    pub(super) fn portable(&self, root: &Path) -> Self {
        let root = root.to_string_lossy();
        let normalize = |text: &str| text.replace(root.as_ref(), "{root}");
        Self {
            program: normalize(&self.program),
            args: self.args.iter().map(|arg| normalize(arg)).collect(),
            env: self
                .env
                .iter()
                .map(|(key, value)| (key.clone(), normalize(value)))
                .collect(),
            cwd: normalize(&self.cwd),
        }
    }
}

pub(super) fn configurations(
    root: &Path,
    project: &ProjectConfig,
    ci: &CiProjectConfig,
    pins: &Value,
    kind: Option<PipelineKind>,
    resolve_graphs: bool,
) -> Result<BTreeMap<String, Entry>> {
    let mut entries = BTreeMap::new();
    let process =
        Process::new(root, BTreeMap::new()).with_toolchain(required_pin(pins, "stable_toolchain")?);
    for (name, lane) in &ci.lanes {
        let schedules = |candidate: &PipelineKind| {
            !lane.kinds_refused.contains_key(candidate.name())
                && lane
                    .kinds_gitlab
                    .iter()
                    .chain(&lane.kinds_github)
                    .any(|configured| configured == candidate.name())
        };
        let chosen = kind.map_or_else(
            || {
                std::iter::once(PipelineKind::Main)
                    .chain(PipelineKind::value_variants().iter().copied())
                    .filter(|kind| kind.is_full())
                    .find(schedules)
            },
            |kind| Some(kind).filter(schedules),
        );
        let Some(kind) = chosen else {
            continue;
        };
        for (index, step) in lane.steps.iter().enumerate() {
            let rendered_kind = if kind.is_full() || kind == PipelineKind::Bench {
                kind
            } else {
                PipelineKind::Main
            };
            let args = step.args_in(rendered_kind.name());
            let role = step.program.as_deref().unwrap_or(&lane.program);
            let direct = step.suite_request(lane, args).or_else(|| match args {
                [test, request @ ..] if role == consts::SELF_PROGRAM && test == "test" => {
                    Some(request)
                }
                _ => None,
            });
            if direct.is_none() && !test_entrypoint(role, args) {
                continue;
            }
            let id = format!("{name}/{}", index + 1);
            let program = if role == consts::SELF_PROGRAM {
                env::current_exe()
                    .context("locate xtask test runner")?
                    .into_os_string()
            } else {
                project.tools.program(role).into()
            };
            let mut command = process.command(program);
            let rendered_args = args
                .iter()
                .map(|arg| declared_arg(arg, &process, pins))
                .collect::<Result<Vec<_>>>()?;
            command.args(&rendered_args);
            command.envs(declared_vars(step, &process, pins)?);
            let runner = Invocation::from_command(&command);
            let native_graph_reason = native_graph_reason(lane);
            let test = direct
                .filter(|_| resolve_graphs && native_graph_reason.is_none())
                .map(|request| {
                    Configuration::resolve(
                        project,
                        root,
                        &rendered_args[args.len() - request.len()..],
                        runner.env.clone(),
                        test_targets_for_platform,
                    )
                    .with_context(|| format!("resolve test configuration {id}"))
                })
                .transpose()?
                .filter(|cfg| {
                    let lane = cfg.lane();
                    lane.lane != project.test.loom_lane
                        && !matches!(&lane.runner, TestRunner::Cargo(cargo) if cargo.doc)
                });
            entries.insert(
                id.clone(),
                Entry {
                    name: id,
                    runner,
                    test,
                    native_graph_reason,
                },
            );
        }
    }
    Ok(entries)
}

fn native_graph_reason(lane: &CiLaneConfig) -> Option<String> {
    if !lane.os.is_empty() && !lane.os.iter().any(|platform| platform == OS) {
        return Some(format!(
            "native unit graph requires {}",
            lane.os.join(" or ")
        ));
    }
    if let Some(semantics) = &lane.semantics {
        let architectures: Vec<_> = semantics
            .capabilities
            .iter()
            .filter_map(|capability| capability.strip_prefix("arch:"))
            .collect();
        if !architectures.is_empty() && !architectures.contains(&ARCH) {
            return Some(format!(
                "native unit graph requires {}",
                architectures.join(" or ")
            ));
        }
    }
    None
}

pub(super) fn stress(root: &Path, project: &ProjectConfig) -> Result<BTreeMap<String, Entry>> {
    Ok(kithara_devtools::stress::default_configurations(project)?
        .into_iter()
        .map(|(name, args)| {
            let mut command = Command::new(project.tools.program("just"));
            command.args(args).current_dir(root);
            let runner = Invocation::from_command(&command);
            (
                name.clone(),
                Entry {
                    name,
                    runner,
                    test: None,
                    native_graph_reason: None,
                },
            )
        })
        .collect())
}

fn test_entrypoint(role: &str, args: &[String]) -> bool {
    (role == "just" && matches!(args, [test, _, ..] if test == "test"))
        || (role == "just"
            && matches!(args, [platform, _, test, ..] if platform == "platform" && test == "test"))
        || matches!(args, [command, ..] if role == "cargo" && matches!(command.as_str(), "test" | "nextest"))
}
