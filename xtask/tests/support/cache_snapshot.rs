use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    sync::mpsc,
    thread,
};

use fs4::TryLockError;
use kithara_devtools::lock::FileLock;
use nix::{
    sys::{
        signal::{Signal, kill, killpg},
        stat::Mode,
    },
    unistd::{Pid, mkfifo},
};

use super::*;
use crate::testing::install_script;

/// Minimal `rc` stub for snapshot client tests. Aliases take a name,
/// endpoint, and credentials. Missing objects exit 5, refusals exit 4 with
/// stderr reasons, listings return prefix archives, and unknown commands
/// exit with usage errors.
fn rc(directory: &Path) -> PathBuf {
    let store = directory.join("store");
    let program = directory.join("rc");
    install_script(
        &program,
        &format!(
            r#"#!/bin/sh
store='{store}'
case "$1" in
alias) [ "$#" -eq 6 ] || {{ echo "alias set takes a name, an endpoint and two credentials: $*" >&2; exit 2; }} ;;
object)
  case "$3" in
  *denied.tar) echo "Access denied: $3" >&2; exit 4 ;;
  *) [ -f "$store/$3" ] || {{ echo "Not found: $3" >&2; exit 5; }} ;;
  esac ;;
--json)
  case "$4" in
  */listed/) printf '%s' '{{"items":[{{"key":"target-snapshots/listed/sub/","is_dir":true}},{{"key":"target-snapshots/listed/b.tar","size_bytes":1,"is_dir":false}},{{"key":"target-snapshots/listed/a.tar","size_bytes":1,"is_dir":false}},{{"key":"target-snapshots/listed/notes.txt","size_bytes":1,"is_dir":false}}],"truncated":false}}' ;;
  *)
    printf '{{"items":['
    separator=''
    for object in "$store/$4"*.tar; do
      [ -f "$object" ] || continue
      printf '%s{{"key":"%s","size_bytes":1,"is_dir":false}}' "$separator" "${{object#"$store"/snapshot/*/}}"
      separator=','
    done
    printf '],"truncated":false}}' ;;
  esac ;;
put) echo "$2" >> '{transfers}' && mkdir -p "$store/$(dirname "$3")" && cp "$2" "$store/$3" ;;
get) echo "$3" >> '{transfers}' && cp "$store/$2" "$3" ;;
*) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            store = store.display(),
            transfers = transfers(directory).display()
        ),
    );
    program
}

/// The local file of every archive the fake `rc` uploaded or downloaded.
fn transfers(directory: &Path) -> PathBuf {
    directory.join("transfers")
}

/// Every archive a lane moved sat in the scratch of its build directory,
/// and none outlived the move.
fn assert_staged_in_scratch(directory: &Path, build: &Path, moves: usize) {
    let scratch = build.join(consts::BUILD_SCRATCH);
    let transfers = fs::read_to_string(transfers(directory)).unwrap_or_default();
    let staged: Vec<&Path> = transfers.lines().map(Path::new).collect();
    assert_eq!(staged.len(), moves, "archives moved: {staged:?}");
    for archive in staged {
        assert!(
            archive.parent() == Some(scratch.as_path()),
            "{} was staged outside {}",
            archive.display(),
            scratch.display()
        );
        assert!(!archive.exists(), "{} outlived its move", archive.display());
    }
}

fn client(program: PathBuf) -> Client {
    Client {
        program,
        bucket: "kithara-review".to_owned(),
        endpoint: "http://cache:9000".to_owned(),
        environment: BTreeMap::from([
            ("AWS_ACCESS_KEY_ID".to_owned(), "key".to_owned()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), "secret".to_owned()),
        ]),
        configuration: tempfile::tempdir().expect("private snapshot client configuration"),
    }
}

#[test]
fn cancelling_source_publication_removes_its_private_git_home() {
    const CHILD: &str = "KITHARA_SOURCE_CANCEL_TEST";
    let Some(directory) = env::var_os(CHILD).map(PathBuf::from) else {
        let directory = tempfile::tempdir().unwrap();
        mkfifo(
            &directory.path().join("release"),
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
        .unwrap();
        let ready = directory.path().join("ready");
        mkfifo(&ready, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        install_script(
            &bin.join("cargo"),
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$$\" \"$CARGO_HOME\" > '{}'\nread release < '{}'\n",
                ready.display(),
                directory.path().join("release").display()
            ),
        );
        let mut path = vec![bin];
        path.extend(env::split_paths(&env::var_os("PATH").unwrap()));
        let mut child = child::spawn(Command::new(env::current_exe().unwrap())
                .args(["--exact", "ci::cache::snapshot::client_tests::cancelling_source_publication_removes_its_private_git_home", "--nocapture"])
                .env(CHILD, directory.path())
                .env("SCCACHE_BUCKET", "kithara-review")
                .env("SCCACHE_ENDPOINT", "http://cache:9000")
                .env("AWS_ACCESS_KEY_ID", "key")
                .env("AWS_SECRET_ACCESS_KEY", "secret")
                .env("PATH", env::join_paths(path).unwrap())
                .stdout(Stdio::null()).stderr(Stdio::null())).unwrap();
        let (send, receive) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(File::open(ready).unwrap());
            let mut line = String::new();
            lines.read_line(&mut line).unwrap();
            let (pid, home) = line.trim_end().split_once(' ').unwrap();
            send.send((PathBuf::from(home), Pid::from_raw(pid.parse().unwrap())))
                .unwrap();
        });
        let (home, fetch_group) = receive
            .recv_timeout(consts::GRACE)
            .expect("publisher started a private fetch");
        assert!(home.is_dir());
        kill(
            Pid::from_raw(i32::try_from(child.id()).unwrap()),
            Signal::SIGTERM,
        )
        .unwrap();
        let waited = child::supervise(&mut child, None, Some(consts::GRACE));
        if waited.is_err() || home.exists() {
            let _ = killpg(fetch_group, Signal::SIGKILL);
        }
        let status = waited.unwrap();
        reader.join().unwrap();
        assert!(!status.success());
        assert!(
            !home.exists(),
            "cancelled publisher must release private Git state"
        );
        assert!(
            !directory
                .path()
                .join("cargo")
                .join(Sources::MARKER)
                .exists()
        );
        return;
    };
    let root = directory.join("checkout");
    let home = directory.join("cargo");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    let cancel = Cancel::install().unwrap();
    publish_sources(
        &root,
        &home,
        &directory.join("build"),
        &rc(&directory),
        &cancel,
    )
    .expect("publication must not finish before cancellation");
}

#[test]
fn cancelling_a_publisher_waiting_for_cargo_releases_its_private_home() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("checkout");
    let home = directory.path().join("cargo");
    let bin = directory.path().join("bin");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    let ready = directory.path().join("private-home");
    install_script(
        &bin.join("cargo"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$CARGO_HOME\" > '{}'\n",
            ready.display()
        ),
    );
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join(Sources::LOCK))
        .unwrap();
    let held = FileLock::try_exclusive(file).unwrap();
    let executable = env::current_exe().unwrap();
    let publisher = cargo::profile_dir(&executable).unwrap().join("xtask");
    assert!(
        publisher.is_file(),
        "Cargo builds the CLI alongside integration tests"
    );
    let mut path = vec![bin];
    path.extend(env::split_paths(&env::var_os("PATH").unwrap()));
    let mut child = child::spawn(
        Command::new(publisher)
            .current_dir(&root)
            .args(["ci", "cache", "snapshot", "publish-sources", "--cargo-home"])
            .arg(&home)
            .arg("--build")
            .arg(directory.path().join("build"))
            .arg("--rc")
            .arg(rc(directory.path()))
            .env("SCCACHE_BUCKET", "kithara-review")
            .env("SCCACHE_ENDPOINT", "http://cache:9000")
            .env("AWS_ACCESS_KEY_ID", "key")
            .env("AWS_SECRET_ACCESS_KEY", "secret")
            .env("PATH", env::join_paths(path).unwrap())
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
    )
    .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let mut output = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            output.push_str(&line);
            if line.contains("waiting for Cargo dependency source cache") {
                send.send(()).unwrap();
                break;
            }
            line.clear();
        }
        reader.read_to_string(&mut output).unwrap();
        output
    });
    let waiting = receive.recv_timeout(consts::GRACE);
    if let Err(error) = waiting {
        let _ = child::stop(&mut child, "source publisher fixture");
        let output = reader.join().unwrap();
        panic!("publisher must reach the contended source lock: {error}\n{output}");
    }
    let private = PathBuf::from(fs::read_to_string(&ready).unwrap().trim_end());
    assert!(private.is_dir());
    kill(
        Pid::from_raw(i32::try_from(child.id()).unwrap()),
        Signal::SIGTERM,
    )
    .unwrap();
    let status = child::supervise(&mut child, None, Some(consts::GRACE)).unwrap();
    reader.join().unwrap();
    assert!(!status.success());
    assert!(
        !private.exists(),
        "cancellation must unwind while the unrelated Cargo lock stays held"
    );
    assert!(matches!(
        FileLock::try_shared(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(home.join(Sources::LOCK))
                .unwrap()
        ),
        Err(TryLockError::WouldBlock)
    ));
    drop(held);
}

#[test]
fn an_evicted_lane_restores_its_outputs_and_keeps_its_live_lease() {
    const CHILD: &str = "KITHARA_TARGET_LAYER_TEST";
    let Some(directory) = env::var_os(CHILD).map(PathBuf::from) else {
        let directory = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", "ci::cache::snapshot::client_tests::an_evicted_lane_restores_its_outputs_and_keeps_its_live_lease", "--nocapture"])
                .env(CHILD, directory.path())
                .env("SCCACHE_BUCKET", "kithara-review")
                .env("SCCACHE_ENDPOINT", "http://cache:9000")
                .env("AWS_ACCESS_KEY_ID", "key")
                .env("AWS_SECRET_ACCESS_KEY", "secret")
                .output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let rc = rc(&directory);
    let root = directory.join("checkout");
    fs::create_dir_all(root.join(".config")).unwrap();
    fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::write(root.join(".config/ci-pins.toml"), "llvm_version = '23'").unwrap();
    let target = directory.join("target");
    fs::create_dir_all(&target).unwrap();
    let home = directory.join("cargo");
    fs::write(target.join(consts::SOURCES_RECORD), "held\n").unwrap();
    let partial = target.join("partial-output");
    fs::write(&partial, "unrelated partial build").unwrap();
    assert_eq!(
        restore_for_lane("lint", &target, &root, &home, &rc).unwrap(),
        None
    );
    fs::write(target.join(Snapshot::MARKER), "a".repeat(64)).unwrap();
    assert_eq!(
        restore_for_lane("lint", &target, &root, &home, &rc).unwrap(),
        None
    );
    assert!(!target.join(Snapshot::MARKER).exists());
    fs::remove_file(partial).unwrap();
    let fingerprint = restore_for_lane("lint", &target, &root, &home, &rc)
        .unwrap()
        .expect("an empty store needs a publisher");
    let output = target.join("debug/build/dependency/out/generated.rs");
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(&output, "pub const VALUE: u8 = 7;").unwrap();
    filetime::set_file_mtime(
        &output,
        filetime::FileTime::from_unix_time(1_600_000_000, 123_456_789),
    )
    .unwrap();
    let modified = fs::metadata(&output).unwrap().modified().unwrap();
    fs::write(target.join(lease::FILE), "old lease").unwrap();
    fs::write(target.join(lease::HEARTBEAT), "old heartbeat").unwrap();
    fs::write(
        target.join(consts::IOS_BUILD_RETENTION_MARKER),
        "old custody",
    )
    .unwrap();
    for prefix in ["", "wasm32-unknown-unknown"] {
        let report = target
            .join(prefix)
            .join(consts::CARGO_TIMINGS_DIR)
            .join(consts::CARGO_TIMING_FILE);
        fs::create_dir_all(report.parent().unwrap()).unwrap();
        fs::write(report, "another job's timing evidence").unwrap();
    }
    publish_for_lane(&target, &fingerprint, &rc, &root).unwrap();
    assert_eq!(
        fs::read_to_string(target.join(Snapshot::MARKER)).unwrap(),
        fingerprint
    );

    fs::remove_dir_all(&target).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join(lease::FILE), "live lease").unwrap();
    fs::write(target.join(lease::HEARTBEAT), "live heartbeat").unwrap();
    fs::write(target.join(consts::SOURCES_RECORD), "current claim").unwrap();
    assert_eq!(
        restore_for_lane("lint", &target, &root, &home, &rc).unwrap(),
        None
    );
    assert_staged_in_scratch(&directory, &target, 2);
    assert!(!target.join(consts::IOS_BUILD_RETENTION_MARKER).exists());
    assert!(!Command::new("false").status().unwrap().success());
    for prefix in ["", "wasm32-unknown-unknown"] {
        assert!(
            !target.join(prefix).join(consts::CARGO_TIMINGS_DIR).exists(),
            "failed jobs must not collect restored timing evidence"
        );
    }
    assert_eq!(
        fs::read_to_string(target.join(Snapshot::MARKER)).unwrap(),
        fingerprint
    );
    let stored = directory.join("store/snapshot/kithara-review/target-snapshots");
    fs::remove_dir_all(stored).unwrap();
    assert_eq!(
        restore_for_lane("lint", &target, &root, &home, &rc).unwrap(),
        Some(fingerprint)
    );

    assert_eq!(
        fs::read_to_string(&output).unwrap(),
        "pub const VALUE: u8 = 7;"
    );
    assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), modified);
    assert_eq!(fs::read(target.join(lease::FILE)).unwrap(), b"live lease");
    assert_eq!(
        fs::read(target.join(lease::HEARTBEAT)).unwrap(),
        b"live heartbeat"
    );
    assert_eq!(
        fs::read(target.join(consts::SOURCES_RECORD)).unwrap(),
        b"current claim"
    );
}

/// Treating a refusal as "absent" triggers an upload that the store also
/// refuses. The resulting error then blames the wrong step.
#[test]
fn a_refused_lookup_is_a_failure_not_an_absent_object() {
    let directory = tempfile::tempdir().unwrap();
    let client = client(rc(directory.path()));

    let error = client
        .exists("target-snapshots/fingerprint/denied.tar")
        .expect_err("a refused lookup must not read as absent");
    assert!(error.to_string().contains("Access denied"), "{error}");
}

#[test]
fn the_latest_snapshot_is_the_highest_archive_listed() {
    let directory = tempfile::tempdir().unwrap();
    let client = client(rc(directory.path()));

    assert_eq!(
        client
            .latest(Snapshot::PREFIX, "listed")
            .unwrap()
            .as_deref(),
        Some("target-snapshots/listed/b.tar")
    );
    assert_eq!(client.latest(Snapshot::PREFIX, "unlisted").unwrap(), None);
}

fn locked_git_fixture(root: &Path, cargo_home: &Path) -> Result<()> {
    let dependency = root
        .parent()
        .context("fixture checkout has a parent")?
        .join("git-dependency");
    fs::create_dir_all(dependency.join("src"))?;
    fs::write(dependency.join("src/lib.rs"), "pub fn source() {}\n")?;
    fs::write(
        dependency.join("Cargo.toml"),
        "[package]\nname = \"locked-git-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    for arguments in [
        &["init", "--quiet"][..],
        &["add", "."][..],
        &[
            "-c",
            "user.name=Source fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "locked source",
        ][..],
    ] {
        run_command(
            Command::new("git")
                .arg("-C")
                .arg(&dependency)
                .args(arguments),
            "seed locked Git source",
        )?;
    }
    let url = reqwest::Url::from_file_path(&dependency).expect("absolute fixture repository URL");
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"source-fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n[dependencies]\nlocked-git-fixture = {{ git = \"{url}\" }}\n"
        ),
    )?;
    run_command(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(root)
            .env("CARGO_HOME", cargo_home)
            .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never"),
        "lock Git source fixture",
    )?;
    Ok(())
}

fn assert_only_locked_git_sources(home: &Path) -> Result<()> {
    assert!(!home.join("git/checkouts/obsolete").exists());
    assert!(!home.join("git/db/obsolete").exists());
    let repositories = fs::read_dir(home.join("git/checkouts"))?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(repositories.len(), 1);
    let revisions = fs::read_dir(repositories[0].path())?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(revisions.len(), 1);
    assert!(
        fs::read_to_string(revisions[0].path().join("Cargo.toml"))?.contains("locked-git-fixture")
    );
    Ok(())
}

fn source_layer_env(command: &mut Command, directory: &Path, bucket: &str) {
    command
        .env("KITHARA_SOURCE_LAYER_TEST", directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("SCCACHE_BUCKET", bucket)
        .env("SCCACHE_ENDPOINT", "http://cache:9000")
        .env("AWS_ACCESS_KEY_ID", "key")
        .env("AWS_SECRET_ACCESS_KEY", "secret");
}

/// A failed fetch cannot publish. A later restore carries only locked Git
/// sources, stages archives in private scratch, and stays in the job bucket.
#[test]
fn the_source_layer_travels_through_the_jobs_own_bucket() {
    let directory = tempfile::tempdir().unwrap();
    let bucket = "kithara-source-job";
    let mut publish = Command::new(env::current_exe().unwrap());
    source_layer_env(&mut publish, directory.path(), bucket);
    let output = publish
        .args(kithara_devtools_context::common::child_test_args(
            module_path!(),
            "source_layer_child",
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let mut foreign = Command::new(env::current_exe().unwrap());
    source_layer_env(&mut foreign, directory.path(), "kithara-other-job");
    let output = foreign
        .args(kithara_devtools_context::common::child_test_args(
            module_path!(),
            "source_layer_foreign_bucket_child",
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "foreign bucket child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "run by the_source_layer_travels_through_the_jobs_own_bucket"]
fn source_layer_child() {
    let directory =
        PathBuf::from(env::var_os("KITHARA_SOURCE_LAYER_TEST").expect("source layer test root"));
    let bucket = env::var("SCCACHE_BUCKET").expect("job cache bucket");
    let rc = rc(&directory);
    let root = directory.join("checkout");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"source-fixture\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    fs::write(root.join("lib.rs"), "").unwrap();
    let recorded = directory.join("recorded");
    fs::create_dir_all(recorded.join("registry/cache")).unwrap();
    fs::write(recorded.join("registry/cache/dependency.crate"), b"crate").unwrap();
    for path in [
        "git/checkouts/obsolete/1234567/leaked",
        "git/db/obsolete/leaked",
    ] {
        let path = recorded.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"unreferenced source").unwrap();
    }

    let build = directory.join("build");
    let cancel = Cancel::install().unwrap();
    let error = publish_sources(&root, &recorded, &build, &rc, &cancel)
        .expect_err("failed fetch cannot publish an incomplete layer");
    assert!(
        error
            .to_string()
            .contains("fetch locked dependency sources")
    );
    assert!(!directory.join("store").exists());
    assert!(!recorded.join(Sources::MARKER).exists());
    locked_git_fixture(&root, &recorded).expect("prepare locked Git source");
    for repository in fs::read_dir(recorded.join("git/checkouts")).unwrap() {
        let repository = repository.unwrap();
        if repository.file_name() != "obsolete" {
            fs::remove_dir_all(repository.path()).unwrap();
        }
    }
    publish_sources(&root, &recorded, &build, &rc, &cancel).expect("the default branch publishes");
    assert!(
        !recorded.join(Sources::MARKER).exists(),
        "publishing does not install private Git into the shared home"
    );
    assert!(
        matches!(
            restore_sources(&root, &recorded, &build, &rc).unwrap(),
            Restored::Layer(_)
        ),
        "the publisher must restore its own missing locked Git"
    );
    fs::remove_dir_all(&recorded).unwrap();
    publish_sources(&root, &recorded, &build, &rc, &cancel)
        .expect("a complete source layer is reused without reading the local Cargo home");
    let read = directory.join("read");
    let restored = restore_sources(&root, &read, &build, &rc).expect("a branch restores");
    assert_staged_in_scratch(&directory, &build, 3);

    let Restored::Layer(object) = restored else {
        panic!("the layer the scope published was not found: {restored:?}");
    };
    assert!(
        directory
            .join("store/snapshot")
            .join(&bucket)
            .join(&object)
            .is_file(),
        "{object} is not in the job's own bucket"
    );
    assert!(
        !directory.join("store/snapshot/kithara-other-job").exists(),
        "publication wrote another job bucket"
    );
    assert_eq!(
        fs::read(read.join("registry/cache/dependency.crate")).unwrap(),
        b"crate"
    );
    assert_only_locked_git_sources(&read).expect("restored source inventory");
    assert_eq!(
        read_marker(&read, Sources::MARKER).unwrap().as_deref(),
        Some(sources_fingerprint(&root).unwrap().as_str())
    );
}

#[test]
#[ignore = "run by the_source_layer_travels_through_the_jobs_own_bucket"]
fn source_layer_foreign_bucket_child() {
    let directory =
        PathBuf::from(env::var_os("KITHARA_SOURCE_LAYER_TEST").expect("source layer test root"));
    let root = directory.join("checkout");
    let home = directory.join("foreign");
    let restored = restore_sources(&root, &home, &directory.join("build"), &rc(&directory))
        .expect("a foreign bucket lookup");
    assert_eq!(
        restored,
        Restored::Absent,
        "another job bucket must not restore this layer"
    );
    assert!(!home.join(Sources::MARKER).exists());
}
