use std::{fs, path::Path, process::Command};

use clap::Parser;
use kithara_devtools_context::Ctx;
use kithara_devtools_test::{TestArgs, run};
use kithara_test_args::discovery::test_targets_for_platform;

#[derive(Parser)]
struct Request {
    #[command(flatten)]
    args: TestArgs,
}

#[test]
fn automatic_ready_selection_allows_zero_eligible_tests_without_changing_cargo_scope() {
    let (temporary, ctx) = excluded_binary_workspace();
    let root = temporary.path();
    let target = root.join("target");

    run_request(
        &ctx,
        &[
            "--execution-filter=binary_id(=subject::excluded)",
            "--filter-origin=automatic",
        ],
    )
    .expect("automatic Ready selection can leave zero eligible tests");
    assert_original_targets(&target);

    let strict_automatic = run_request(
        &ctx,
        &[
            "--execution-filter=binary_id(=subject::excluded)",
            "--filter-origin=automatic",
            "--no-tests=fail",
        ],
    );
    assert!(strict_automatic.is_err());

    let explicit = run_request(&ctx, &["--execution-filter=binary_id(=subject::excluded)"]);
    assert!(
        explicit.is_err(),
        "an explicit empty execution filter stays strict: {explicit:?}"
    );
    assert_original_targets(&target);

    run_request(
        &ctx,
        &[
            "--execution-filter=binary_id(=subject::excluded)",
            "--no-tests=pass",
        ],
    )
    .expect("an explicit no-tests override still allows an empty run");
    assert_original_targets(&target);

    let narrowed = run_request(&ctx, &["--narrow=binary_id(=subject::excluded)"]);
    assert!(
        narrowed.is_err(),
        "an explicit narrow filter stays strict: {narrowed:?}"
    );

    let failing_case = run_request(
        &ctx,
        &[
            "--execution-filter=binary_id(=subject)",
            "--filter-origin=automatic",
        ],
    )
    .expect_err("the selected case fails even when empty selections are allowed");
    assert!(
        failing_case
            .downcast_ref::<kithara_devtools_context::verdict::ChildFailure>()
            .is_some(),
        "{failing_case:#}"
    );
    assert!(
        failing_case
            .to_string()
            .contains("unaffected_contract_must_not_run"),
        "{failing_case:#}"
    );
}

fn run_request(ctx: &Ctx, args: &[&str]) -> anyhow::Result<()> {
    run(
        &Request::try_parse_from(std::iter::once("empty-selection").chain(args.iter().copied()))
            .expect("public TestArgs parse")
            .args,
        ctx,
        test_targets_for_platform,
    )
}

fn excluded_binary_workspace() -> (tempfile::TempDir, Ctx) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    fs::create_dir(root.join(".config")).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("tests")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'subject'\nversion = '0.1.0'\nedition = '2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "#[test]\nfn unaffected_contract_must_not_run() { panic!(\"outside the affected filter\"); }\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/excluded.rs"),
        "#[test]\nfn excluded_contract_must_not_run() { panic!(\"excluded by the profile\"); }\n",
    )
    .unwrap();
    fs::write(
        root.join(".config/xtask.toml"),
        "[test]\ndefault_lane = 'workspace'\ndefault_backend = 'none'\nnextest_config = '.config/nextest.toml'\n[test.flash]\ndefault = false\n[test.net_backends.none]\n[test.lanes.workspace.cargo]\nworkspace = true\n",
    )
    .unwrap();
    fs::write(
        root.join(".config/nextest.toml"),
        "[profile.default]\ndefault-filter = 'not binary_id(=subject::excluded)'\nretries = 0\n[profile.default.junit]\npath = 'junit.xml'\n[profile.fast]\n",
    )
    .unwrap();
    let mut ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).unwrap();
    let env = &mut ctx.config.test.lanes.get_mut("workspace").unwrap().env;
    env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        root.join("target").display().to_string(),
    );
    let cargo_home = root.join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    env.insert("CARGO_HOME".to_owned(), cargo_home.display().to_string());
    env.insert("NEXTEST_PROFILE".to_owned(), "default".to_owned());
    env.insert("RUSTUP_TOOLCHAIN".to_owned(), active_toolchain(root));
    let setup = Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .envs(&ctx.config.test.lanes["workspace"].env)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    (temporary, ctx)
}

fn active_toolchain(root: &Path) -> String {
    if let Some(toolchain) = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return toolchain;
    }
    let output = Command::new("rustup")
        .env_remove("RUSTUP_TOOLCHAIN")
        .args(["show", "active-toolchain"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

fn assert_original_targets(target: &Path) {
    let mut directories = vec![target.to_path_buf()];
    let mut names = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                directories.push(path);
                continue;
            }
            let executable = path
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default()
                == std::env::consts::EXE_EXTENSION;
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt as _;
                executable && entry.metadata().unwrap().permissions().mode() & 0o111 != 0
            };
            if kind.is_file() && executable {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    assert!(
        names.iter().any(|name| name.starts_with("subject-")),
        "original lib test target stays compiled: {names:?}"
    );
    assert!(
        names.iter().any(|name| name.starts_with("excluded-")),
        "original integration target stays compiled: {names:?}"
    );
}
