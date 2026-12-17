use clap::{Parser, Subcommand};
use kithara_devtools::{CoreCommand, Ctx, lint::LintCommand, stress::StressCommand};

mod affected;
mod agent_hook;
mod android;
mod apple;
mod apple_docgen;
mod child;
mod ci;
mod config;
mod digest;
mod fuzz;
mod job;
#[cfg(unix)]
mod measure_child;
mod miri;
mod mutants;
mod parity;
mod platform_targets;
mod publish;
mod release;
mod self_cache;
mod sysroot;
mod test_server;
mod test_utils;
#[cfg(test)]
mod testing;
mod wasm;

use android::AndroidCommand;
use apple::AppleCommand;
use ci::CiArgs;
use mutants::MutantsArgs;
use parity::ParityArgs;
use publish::PublishArgs;
use release::ReleaseArgs;
use self_cache::SelfCacheArgs;
use wasm::WasmCommand;

#[derive(Clone, Copy, Debug, clap::ValueEnum, derive_more::Display)]
enum BuildProfile {
    #[display("debug")]
    Debug,
    #[display("release")]
    Release,
}

#[derive(Debug, Parser)]
#[command(
    name = "xtask",
    about = "Workspace automation tasks for kithara",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("KITHARA_XTASK_RUSTC_VERSION"), ")")
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Android build tasks.
    Android {
        #[command(subcommand)]
        command: AndroidCommand,
    },
    /// Apple build tasks.
    Apple {
        #[command(subcommand)]
        command: AppleCommand,
    },
    /// WASM build and post-build tasks.
    Wasm {
        #[command(subcommand)]
        command: WasmCommand,
    },
    /// Dedicated `GitLab` CI automation.
    Ci(CiArgs),
    /// Verify test utilities outside workspace feature unification.
    TestUtils,
    /// Explain which test builds and targets a change can affect.
    Affected(affected::AffectedArgs),
    /// Run libFuzzer targets under the policy their manifest declares.
    Fuzz(fuzz::FuzzArgs),
    /// Verify or replay the fuzz custody envelope a CI artifact carried.
    FuzzCustody(fuzz::CustodyArgs),
    /// Run or validate the declared Miri selection.
    Miri(miri::MiriArgs),
    /// Measure one native child without changing its execution environment.
    #[cfg(unix)]
    MeasureChild(measure_child::MeasureChildArgs),
    /// Publish all public crates to crates.io in dependency order.
    Publish(PublishArgs),
    /// Run explicitly scoped mutation suites.
    Mutants(MutantsArgs),
    /// Photograph the gallery and the shipped studio pages through both hosts
    /// and compare the sets.
    Parity(ParityArgs),
    /// Apple release flow: prepare (stamp manifests) and publish
    /// (GitHub release + `GitLab` mirror).
    Release(ReleaseArgs),
    /// Agent editor/shell hooks for tool-specific adapters.
    AgentHook,
    #[command(hide = true)]
    SelfCache(SelfCacheArgs),
    #[command(flatten)]
    Core(CoreCommand),
}

fn main() -> std::process::ExitCode {
    match work() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // A check that ran and found something is not a crash. Printing it as
        // one — `Error:` and a backtrace through the Rust runtime — reads as a
        // broken tool, which sends the reader looking for a defect that is not
        // there. See `kithara_devtools::verdict`.
        Err(error) => std::process::ExitCode::from(
            u8::try_from(kithara_devtools::verdict::NotClean::report(&error)).unwrap_or(1),
        ),
    }
}

fn work() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .without_time()
        .compact()
        .try_init();
    let cli = Cli::parse();
    #[cfg(unix)]
    if let Command::MeasureChild(args) = &cli.command {
        return measure_child::run(args);
    }
    // Cargo and nextest invoke these from the crate they are building, where
    // the repository root the self-cache resolves stays out of reach.
    if let Command::Android { command } = &cli.command
        && let Some(result) = android::run_native_shim(command)
    {
        return result;
    }
    let _lease: Option<self_cache::GenerationLease> = if matches!(&cli.command, Command::Affected(args) if args.render)
    {
        None
    } else {
        self_cache::lease_current()?
    };
    match &cli.command {
        Command::AgentHook => return agent_hook::run(),
        Command::SelfCache(args) => return self_cache::run(args),
        Command::Ci(args) if ci::is_standalone(args) => return ci::run_standalone(args),
        _ => {}
    }
    let ctx = Ctx::load()?;
    // Held for the life of the process so the host's build-cache budget
    // leaves the shared target directory alone while work runs in it.
    let _target = ci::hold_target(&ctx.root, &|name| std::env::var_os(name))?;

    if let Command::Core(CoreCommand::Lint(args)) = &cli.command
        && (args.command.is_none() || matches!(args.command, Some(LintCommand::Arch(_))))
    {
        miri::check(&ctx)?;
    }

    match cli.command {
        Command::Android { command } => android::run(command, &ctx),
        Command::Apple { command } => apple::run(command, &ctx),
        Command::Wasm { command } => wasm::run(command, &ctx),
        Command::Ci(ref args) => ci::run(args, &ctx),
        Command::TestUtils => test_utils::run(&ctx),
        Command::Affected(ref args) => affected::run(args, &ctx),
        Command::Fuzz(ref args) => fuzz::run(args, &ctx),
        Command::FuzzCustody(ref args) => fuzz::run_custody(args, &ctx),
        Command::Miri(ref args) => miri::run(args, &ctx),
        #[cfg(unix)]
        Command::MeasureChild(ref args) => measure_child::run(args),
        Command::Publish(ref args) => publish::run(args, &ctx),
        Command::Mutants(ref args) => mutants::run(args, &ctx),
        Command::Parity(ref args) => parity::run(args, &ctx),
        Command::Release(ref args) => release::run(args, &ctx),
        Command::AgentHook => agent_hook::run(),
        Command::SelfCache(ref args) => self_cache::run(args),
        Command::Core(CoreCommand::Stress {
            command: StressCommand::Run(args),
        }) => args.run_with_build_admission(&ctx, &|build| {
            ci::admit_linux_build(build, &|name| std::env::var_os(name))
        }),
        Command::Core(cmd) => {
            kithara_devtools::run_with_plugins(&cmd, &ctx, &platform_targets::registry())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use kithara_devtools::CoreCommand;

    use super::{Cli, Command};

    #[test]
    fn ci_shared_plan_is_a_read_only_command() {
        assert!(
            Cli::try_parse_from([
                "xtask",
                "ci",
                "plan",
                "--request",
                "request.json",
                "--policy",
                "policy.json"
            ])
            .is_ok()
        );
    }

    #[test]
    fn agent_hook_uses_payload_without_cli_discriminator() {
        assert!(Cli::try_parse_from(["xtask", "agent-hook"]).is_ok());
        assert!(Cli::try_parse_from(["xtask", "agent-hook", "pre-bash"]).is_err());
    }

    #[test]
    fn self_cache_command_is_available_to_just_transport() {
        assert!(Cli::try_parse_from(["xtask", "self-cache", "probe"]).is_ok());
    }

    #[test]
    fn test_utils_has_a_direct_xtask_command() {
        assert!(matches!(
            Cli::try_parse_from(["xtask", "test-utils"])
                .unwrap()
                .command,
            Command::TestUtils
        ));
    }

    /// `.cargo/config.toml` aliases `cargo xtask` to `cargo run --package xtask`,
    /// which refuses to pick when the package carries several binaries.
    /// Auxiliary entry points live in `bin/`, so the manifest has to name this
    /// file's binary as the default or every `cargo xtask` invocation fails.
    #[test]
    fn the_cargo_xtask_alias_resolves_to_this_binary() {
        let manifest: toml::Table = include_str!("../Cargo.toml").parse().unwrap();

        assert_eq!(
            manifest["package"]
                .get("default-run")
                .and_then(toml::Value::as_str),
            Some("xtask")
        );
    }

    #[test]
    fn quality_lab_commands_are_nested_under_quality() {
        assert!(Cli::try_parse_from(["xtask", "quality", "lab", "list"]).is_ok());
        assert!(Cli::try_parse_from(["xtask", "quality", "lab", "run", "scheduled"]).is_ok());
        assert!(Cli::try_parse_from(["xtask", "quality-lab", "list"]).is_err());
    }

    #[test]
    fn stress_run_commands_are_nested_under_stress() {
        assert!(
            Cli::try_parse_from([
                "xtask",
                "stress",
                "run",
                "--subject-root",
                "/subject",
                "--output",
                "/raw",
                "--count",
                "2",
                "--mode",
                "reproduction",
            ])
            .is_ok()
        );
        assert!(
            Cli::try_parse_from([
                "xtask",
                "stress",
                "report",
                "--raw",
                "/raw",
                "--expected-controller-sha",
                "0123456789abcdef0123456789abcdef01234567",
                "--expected-subject-sha",
                "0123456789abcdef0123456789abcdef01234567",
                "--filter",
                "all()",
                "--count",
                "2",
                "--mode",
                "reproduction",
                "--execute-result",
                "failure",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["xtask", "stress-run"]).is_err());
    }

    #[test]
    fn audit_clippy_fix_accepts_dirty_override_and_scope() {
        let cli = Cli::try_parse_from([
            "xtask",
            "audit-clippy",
            "--fix",
            "--allow-dirty",
            "-p",
            "kithara-ui",
        ])
        .expect("audit-clippy fix CLI");
        let Command::Core(CoreCommand::AuditClippy(args)) = cli.command else {
            panic!("expected audit-clippy command");
        };

        assert!(args.fix);
        assert!(args.allow_dirty);
        assert_eq!(args.paths, ["-p", "kithara-ui"]);
    }
}

mod consts;
