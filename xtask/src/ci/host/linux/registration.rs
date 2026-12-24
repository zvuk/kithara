use std::{collections::BTreeMap, fmt::Write as _, fs, path::Path, process};

use anyhow::{Context, Result, bail};
use reqwest::{
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::{
    container::Container,
    profile::{LinuxHost, LinuxRunner, RepositoryCredential, RunnerTarget, WindowsGuest},
    services::{self, ServiceState},
};
use crate::{
    ci::{bridge::paginated, cache::client_environment, kache, process::Process},
    consts,
};

#[derive(Deserialize)]
struct Registration {
    id: u64,
    name: String,
    status: String,
    busy: bool,
}

#[derive(Deserialize)]
struct Listing {
    runners: Vec<Registration>,
}

#[derive(Deserialize)]
struct JitConfig {
    encoded_jit_config: String,
}

#[derive(Deserialize)]
struct RegistrationToken {
    token: String,
}

#[derive(Serialize)]
struct JitRequest<'a> {
    name: String,
    runner_group_id: u32,
    labels: &'a [String],
    work_folder: &'a str,
}

/// Mint one just-in-time configuration for the runner service.
///
/// The configuration has credentials, works once and expires with its job.
/// The minting token stays on the host. Reject writable archive seeds before
/// reading secrets, pruning registrations or writing configuration.
/// A process id keeps restarts distinct while earlier registrations still exist.
pub(super) fn configure(host: &LinuxHost, runner: &LinuxRunner, env_file: &Path) -> Result<()> {
    let RunnerTarget::Github { repository } = &runner.target else {
        bail!("GitLab workers require native manager configuration");
    };
    super::archives::require_trusted_seed(host)?;
    let credential = host.credential(repository)?;
    let token = read_token(&credential.token_file)?;
    let client = client(&token)?;
    let endpoint = endpoint(credential);

    prune_offline(&client, &endpoint, &runner.name)?;

    let request = JitRequest {
        name: format!("{}-{}", runner.name, process::id()),
        runner_group_id: 1,
        labels: &runner.labels,
        work_folder: "_work",
    };
    let response = client
        .post(format!("{endpoint}/generate-jitconfig"))
        .json(&request)
        .send()
        .context("requesting a just-in-time runner configuration")?;
    if !response.status().is_success() {
        bail!(
            "GitHub refused a runner configuration for {}: {}",
            runner.name,
            response.status()
        );
    }
    let config: JitConfig = response
        .json()
        .context("reading the just-in-time runner configuration")?;

    write_secret(
        env_file,
        &runtime_environment(runner, &config.encoded_jit_config)?,
    )?;
    write_kache(host, runner)?;
    info!(runner = runner.name, "runner configuration written");
    Ok(())
}

/// Everything a runner's container starts with that is not the same for every
/// runner: its registration, its trust scope, and its scope's store.
///
/// The store host file is read and completed on every start. Older files can
/// miss keys added later, whose defaults live in this binary. Compose starts
/// from the same file, so it gets the same store and scope.
fn runtime_environment(runner: &LinuxRunner, jit_config: &str) -> Result<String> {
    let mut contents = format!(
        "ACTIONS_RUNNER_JITCONFIG={jit_config}\nKITHARA_CACHE_TRUST={}\n",
        runner.cache_trust.as_str()
    );
    let store = client_environment(&runner.sccache_s3_env_file).with_context(|| {
        format!(
            "reading the S3 cache environment for Linux runner {}",
            runner.name
        )
    })?;
    for (name, value) in store {
        writeln!(contents, "{name}={value}")?;
    }
    Ok(contents)
}

/// Write kache's host file for `runner`'s cache scope on every start. This
/// passes updated bucket or budget settings to the next job.
///
/// Every runner of a scope writes the same file, and they start together, so
/// it is replaced whole: a container never reads half of one.
pub(super) fn write_kache(host: &LinuxHost, runner: &LinuxRunner) -> Result<()> {
    let store = client_environment(&runner.sccache_s3_env_file).with_context(|| {
        format!(
            "reading the S3 cache environment for Linux runner {}",
            runner.name
        )
    })?;
    let contents = kache::host_config(
        &store,
        &Path::new(consts::KACHE_MOUNT).join(consts::KACHE_STORE),
        &host.compiler_cache_size,
    )?;
    let directory = Container::kache(host, runner);
    fs::create_dir_all(&directory).with_context(|| format!("creating {}", directory.display()))?;
    if Container::uses_scope_bind(runner) {
        let slots = Container::build_slots(host, runner);
        fs::create_dir_all(&slots).with_context(|| format!("creating {}", slots.display()))?;
    }
    let path = directory.join(consts::KACHE_HOST_FILE);
    staged_host_file(&directory, &contents)?
        .persist(&path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Stage kache's host file in `directory`, ready for its rename.
///
/// The staged file gets the world-readable mode before the rename, so a
/// container never reads a root-only file.
fn staged_host_file(directory: &Path, contents: &str) -> Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::NamedTempFile::new_in(directory)
        .with_context(|| format!("staging kache's host file in {}", directory.display()))?;
    std::io::Write::write_all(&mut staged, contents.as_bytes())?;
    super::permissions::set_mode(staged.path(), consts::WORLD_READABLE)?;
    Ok(staged)
}

/// Mint the token a machine registers itself with, once.
///
/// Containers get single-job config because each job builds a new container.
/// A persistent guest registers once like a physical machine and keeps that
/// registration across restarts. This token expires within one hour whether
/// used or not.
pub(super) fn enrolment_token(host: &LinuxHost, guest: &WindowsGuest) -> Result<String> {
    let credential = host.credential(&guest.repository)?;
    let token = read_token(&credential.token_file)?;
    let client = client(&token)?;
    let response = client
        .post(format!(
            "https://api.github.com/repos/{}/actions/runners/registration-token",
            credential.name
        ))
        .send()
        .context("requesting a runner registration token")?;
    if !response.status().is_success() {
        bail!("GitHub refused a registration token: {}", response.status());
    }
    let minted: RegistrationToken = response
        .json()
        .context("reading the runner registration token")?;
    Ok(minted.token)
}

/// Whether a runner of this name is registered and waiting for work. This is
/// the only answer that distinguishes a guest that enrolled from one that
/// booted and did nothing.
pub(super) fn is_online(host: &LinuxHost, guest: &WindowsGuest) -> Result<bool> {
    Ok(registered(host, guest)?.is_some_and(|runner| runner.status == "online"))
}

/// Whether the guest is running a job right now. One that is not registered,
/// or not connected, runs nothing.
pub(super) fn is_busy(host: &LinuxHost, guest: &WindowsGuest) -> Result<bool> {
    Ok(registered(host, guest)?.is_some_and(|runner| runner.busy))
}

/// What GitHub holds under the guest's name, if anything. Asked by name: the
/// listing comes a page at a time, and the fleet's ephemeral runners alone can
/// fill the first one.
fn registered(host: &LinuxHost, guest: &WindowsGuest) -> Result<Option<Registration>> {
    let credential = host.credential(&guest.repository)?;
    let token = read_token(&credential.token_file)?;
    let client = client(&token)?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{}/actions/runners?name={}",
            credential.name, guest.name
        ))
        .send()
        .context("listing the repository's runners")?;
    if !response.status().is_success() {
        bail!("GitHub refused to list runners: {}", response.status());
    }
    let listing: Listing = response.json().context("reading the runner listing")?;
    Ok(listing
        .runners
        .into_iter()
        .find(|runner| runner.name == guest.name))
}

/// Drop registrations left behind by runners that never got a job. An ephemeral
/// runner removes itself once it has served one, but a runner that is restarted
/// or killed first leaves its name registered forever.
fn prune_offline(client: &Client, endpoint: &str, runner: &str) -> Result<()> {
    for stale in registrations(client, endpoint)?
        .iter()
        .filter(|registration| is_prunable(registration, runner))
    {
        let removed = client
            .delete(format!("{endpoint}/{}", stale.id))
            .send()
            .with_context(|| format!("removing the stale runner {}", stale.name))?;
        if !removed.status().is_success() {
            bail!(
                "GitHub refused to remove the stale runner {}: {}",
                stale.name,
                removed.status()
            );
        }
        info!(runner = stale.name, "stale registration removed");
    }
    Ok(())
}

fn is_prunable(registration: &Registration, runner: &str) -> bool {
    registration.status == "offline"
        && !registration.busy
        && is_registration_of(&registration.name, runner)
}

/// Restart running runner services that GitHub no longer registers. Unregistered
/// listeners never get jobs; a restart mints a fresh registration. One
/// repository's failure leaves the others reconciled.
pub(super) fn restart_unregistered(process: &Process, host: &LinuxHost) -> Result<()> {
    restart_unregistered_from(process, host, |repository| {
        let credential = host.credential(repository)?;
        let client = client(&read_token(&credential.token_file)?)?;
        registrations(&client, &endpoint(credential))
    })
}

fn restart_unregistered_from(
    process: &Process,
    host: &LinuxHost,
    mut listing: impl FnMut(&str) -> Result<Vec<Registration>>,
) -> Result<()> {
    process.require_tools(&["systemctl"])?;
    let mut by_repository: BTreeMap<&str, Vec<&LinuxRunner>> = BTreeMap::new();
    for runner in &host.runners {
        if let RunnerTarget::Github { repository } = &runner.target {
            by_repository
                .entry(repository.as_str())
                .or_default()
                .push(runner);
        }
    }
    let mut failures = Vec::new();
    for (repository, runners) in by_repository {
        for failure in restart_repository(process, &runners, || listing(repository)) {
            warn!(
                repository,
                failure = failure.as_str(),
                "runner registrations were not reconciled"
            );
            failures.push(format!("{repository}: {failure}"));
        }
    }
    if !failures.is_empty() {
        bail!(
            "runner registrations were not reconciled: {}",
            failures.join("; ")
        );
    }
    Ok(())
}

/// Reads runs before listing and again before restart. Any run that ended or
/// changed meanwhile can hold a job, so it is left alone.
fn restart_repository(
    process: &Process,
    runners: &[&LinuxRunner],
    listing: impl FnOnce() -> Result<Vec<Registration>>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let mut running = Vec::new();
    for runner in runners {
        match services::service_state(process, &runner.service()) {
            Ok(state) if is_running(&state) => running.push((*runner, state.invocation)),
            Ok(_) => {}
            Err(error) => failures.push(format!("{}: {error:#}", runner.name)),
        }
    }
    if running.is_empty() {
        return failures;
    }
    let held = match listing() {
        Ok(held) => held,
        Err(error) => {
            failures.push(format!("{error:#}"));
            return failures;
        }
    };
    for (runner, invocation) in running {
        if held
            .iter()
            .any(|registration| is_registration_of(&registration.name, &runner.name))
        {
            continue;
        }
        let restarted = services::service_state(process, &runner.service()).and_then(|now| {
            if !is_same_run(&invocation, &now) {
                info!(
                    runner = runner.name,
                    "the unregistered run has already ended"
                );
                return Ok(());
            }
            warn!(
                runner = runner.name,
                "the runner is running without a GitHub registration; restarting it"
            );
            process.run(
                "systemctl",
                &["restart", &runner.service()],
                "restart an unregistered runner",
            )
        });
        if let Err(error) = restarted {
            failures.push(format!("{}: {error:#}", runner.name));
        }
    }
    failures
}

/// A run systemd can name. Without its name a later look could not tell this
/// run from the one that replaces it.
fn is_running(state: &ServiceState) -> bool {
    state.active == "active" && !state.invocation.is_empty()
}

fn is_same_run(invocation: &str, now: &ServiceState) -> bool {
    is_running(now) && now.invocation == invocation
}

/// Whether a registration was minted for the runner of this name: the name
/// followed by the id of the process that minted it.
fn is_registration_of(registration: &str, runner: &str) -> bool {
    registration
        .strip_prefix(runner)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

fn endpoint(credential: &RepositoryCredential) -> String {
    format!(
        "https://api.github.com/repos/{}/actions/runners",
        credential.name
    )
}

/// Every registration the repository holds, across all of GitHub's pages. A
/// listing whose pages disagree with the count GitHub declared is refused:
/// a registration missing from it would read as one that was removed.
fn registrations(client: &Client, endpoint: &str) -> Result<Vec<Registration>> {
    paginated(
        |page| {
            let response = client
                .get(format!("{endpoint}?per_page=100&page={page}"))
                .send()
                .context("listing the repository's runners")?;
            if !response.status().is_success() {
                bail!("GitHub refused to list runners: {}", response.status());
            }
            response.json().context("reading the runner listing")
        },
        Some("runners"),
    )?
    .into_iter()
    .map(|runner| serde_json::from_value(runner).context("reading a runner registration"))
    .collect()
}

fn client(token: &str) -> Result<Client> {
    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(USER_AGENT, HeaderValue::from_static("kithara-ci"));
    headers.insert(consts::API_VERSION, HeaderValue::from_static("2022-11-28"));
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
        .context("the runner token is not a usable header value")?;
    authorization.set_sensitive(true);
    headers.insert(AUTHORIZATION, authorization);
    Client::builder()
        .default_headers(headers)
        .build()
        .context("building the GitHub client")
}

fn read_token(path: &Path) -> Result<String> {
    let token = fs::read_to_string(path)
        .with_context(|| format!("reading the runner token {}", path.display()))?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        bail!("the runner token {} is empty", path.display());
    }
    Ok(token)
}

/// Credentials reach disk unreadable to anyone but their owner, and never pass
/// through a command line where every process on the machine could read them.
pub(super) fn write_secret(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .context("credential file has no parent directory")?;
    fs::create_dir_all(parent).context("creating credential directory")?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).context("staging credentials")?;
    std::io::Write::write_all(&mut staged, contents.as_bytes())?;
    super::permissions::set_mode(staged.path(), consts::OWNER_ONLY)?;
    staged
        .persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, path::Path};

    use super::{
        Registration, ServiceState, is_prunable, is_same_run, registrations,
        restart_unregistered_from, runtime_environment, write_kache,
    };
    use crate::{
        ci::{
            environment::CacheTrust,
            host::linux::{
                container::Container,
                profile::tests::{gitlab_fixture, host_fixture},
            },
            process::{Process, Recording},
        },
        consts,
    };

    /// The shape every Linux host file had: written before the prefix existed.
    fn host_store(directory: &Path) -> std::path::PathBuf {
        let path = directory.join("cache.env");
        std::fs::write(
            &path,
            "SCCACHE_BUCKET=kithara-review\nSCCACHE_ENDPOINT=http://kithara-ci-cache:9000\n\
             SCCACHE_REGION=us-east-1\nSCCACHE_S3_USE_SSL=false\nAWS_ACCESS_KEY_ID=key\n\
             AWS_SECRET_ACCESS_KEY=secret\nAWS_EC2_METADATA_DISABLED=true\n",
        )
        .expect("write the host store");
        super::super::permissions::set_mode(&path, consts::OWNER_ONLY)
            .expect("restrict the host store");
        path
    }

    /// A container merges its host file with defaults from this binary, so
    /// older files missing new keys still get them.
    #[test]
    fn a_runner_starts_with_its_completed_store() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut host = host_fixture();
        host.runners[0].sccache_s3_env_file = host_store(directory.path());

        let contents =
            runtime_environment(&host.runners[0], "jit").expect("the environment must render");

        for line in [
            "ACTIONS_RUNNER_JITCONFIG=jit",
            "SCCACHE_BUCKET=kithara-review",
            "SCCACHE_S3_KEY_PREFIX=sccache",
            "AWS_SECRET_ACCESS_KEY=secret",
        ] {
            assert!(
                contents.lines().any(|entry| entry == line),
                "{line}:\n{contents}"
            );
        }
    }

    #[test]
    fn a_trusted_runner_marks_only_its_own_job_as_trusted() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut host = host_fixture();
        let store = host_store(directory.path());
        for runner in &mut host.runners {
            runner.sccache_s3_env_file.clone_from(&store);
        }
        host.runners[0].cache_trust = CacheTrust::Trusted;
        host.runners[1].cache_trust = CacheTrust::Review;

        let trusted = runtime_environment(&host.runners[0], "jit").unwrap();
        let review = runtime_environment(&host.runners[1], "jit").unwrap();

        assert!(
            trusted.contains("KITHARA_CACHE_TRUST=trusted\n"),
            "{trusted}"
        );
        assert!(review.contains("KITHARA_CACHE_TRUST=review\n"), "{review}");
        assert!(!review.contains("KITHARA_CACHE_TRUST=trusted"), "{review}");
    }

    /// Runner startup writes kache's host file inside its trust mount. It sets
    /// the trust bucket, a mounted store, and the profile budget.
    #[test]
    fn a_runner_start_names_its_trusts_kache() {
        #[cfg(unix)]
        fn mode(path: &Path) -> u32 {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::metadata(path)
                .expect("the host file metadata")
                .permissions()
                .mode()
                & 0o777
        }
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut host = host_fixture();
        host.cache_root = directory.path().join("cache");
        host.runners[0].sccache_s3_env_file = host_store(directory.path());
        let kache = Container::kache(&host, &host.runners[0]);

        // The staged file is world-readable before its rename. A job container
        // that starts during the write never meets a root-only host file.
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&kache).expect("the kache mount");
            let staged = super::staged_host_file(&kache, "staged\n").expect("the host file stages");
            assert_eq!(
                mode(staged.path()),
                consts::WORLD_READABLE,
                "the staged file is world-readable before the rename"
            );
        }

        write_kache(&host, &host.runners[0]).expect("the host file is written");

        let host_file = kache.join(consts::KACHE_HOST_FILE);
        let written = std::fs::read_to_string(&host_file).expect("the host file is readable");
        #[cfg(unix)]
        {
            assert_eq!(
                mode(&host_file),
                consts::WORLD_READABLE,
                "the published file is world-readable"
            );
        }
        let config: toml::Table = toml::from_str(&written).expect("the host file is TOML");
        let cache = config["cache"].as_table().expect("a cache table");
        assert_eq!(
            cache["local_store"].as_str().map(std::path::PathBuf::from),
            Some(Path::new(consts::KACHE_MOUNT).join(consts::KACHE_STORE))
        );
        assert_eq!(
            cache["local_max_size"].as_str(),
            Some(host.compiler_cache_size.as_str())
        );
        assert_eq!(
            cache["remote"]["bucket"].as_str(),
            Some("kithara-review"),
            "{written}"
        );
    }

    fn registration(name: &str, status: &str, busy: bool) -> Registration {
        Registration {
            id: 1,
            name: name.to_owned(),
            status: status.to_owned(),
            busy,
        }
    }

    fn runner(status: &str, busy: bool) -> Registration {
        registration("gerasim13-04-2111338", status, busy)
    }

    #[test]
    fn a_busy_offline_runner_does_not_block_a_new_jit_registration() {
        assert!(!is_prunable(&runner("offline", true), "gerasim13-04"));
        assert!(is_prunable(&runner("offline", false), "gerasim13-04"));
        assert!(!is_prunable(&runner("online", false), "gerasim13-04"));
    }

    #[test]
    fn pruning_spares_registrations_of_runners_whose_names_extend_this_one() {
        assert!(!is_prunable(
            &registration("gerasim13-14-3097278", "offline", false),
            "gerasim13-1"
        ));
        assert!(!is_prunable(
            &registration("gerasim13-01-extra-7", "offline", false),
            "gerasim13-01"
        ));
    }

    fn systemd(reply: &str) -> Process {
        Process::recording(
            Path::new("/"),
            Recording::default().with_reply(&["systemctl", "show"], reply),
        )
    }

    fn running(invocation: &str) -> String {
        format!("ActiveState=active\nResult=success\nInvocationID={invocation}\n")
    }

    fn systemctl(process: Process, verb: &str) -> Vec<String> {
        process
            .recorded()
            .expect("a recording")
            .steps()
            .iter()
            .filter(|step| step.program == "systemctl" && step.args[0] == verb)
            .map(|step| step.args[step.args.len() - 1].clone())
            .collect()
    }

    #[test]
    fn a_running_runner_without_its_own_registration_is_restarted() {
        let host = host_fixture();
        let process = systemd(&running("4f2a"));

        restart_unregistered_from(&process, &host, |repository| {
            Ok(match repository {
                "octocat/kithara" => vec![
                    registration("kithara-ci-octocat-gpu-2579969", "online", true),
                    registration("kithara-ci-octocat-android-2579948", "online", false),
                ],
                _ => vec![registration("kithara-ci-hubot-2643236", "online", false)],
            })
        })
        .expect("every repository listed");

        assert_eq!(systemctl(process, "restart"), [host.runners[0].service()]);
    }

    #[test]
    fn a_service_without_a_named_active_run_is_not_listed_or_restarted() {
        let host = host_fixture();
        for reply in [
            "ActiveState=activating\nResult=success\nInvocationID=4f2a\n",
            "ActiveState=active\nResult=success\nInvocationID=\n",
            "ActiveState=inactive\nResult=success\n",
        ] {
            let process = systemd(reply);
            let listed = Cell::new(0);

            restart_unregistered_from(&process, &host, |_| {
                listed.set(listed.get() + 1);
                Ok(Vec::new())
            })
            .expect("nothing to reconcile");

            assert_eq!(listed.get(), 0, "{reply:?}");
            assert!(systemctl(process, "restart").is_empty(), "{reply:?}");
        }
    }

    #[test]
    fn only_the_run_that_was_read_before_the_listing_is_restarted() {
        let state = |active: &str, invocation: &str| ServiceState {
            active: active.to_owned(),
            invocation: invocation.to_owned(),
            result: "success".to_owned(),
        };

        assert!(is_same_run("4f2a", &state("active", "4f2a")));
        assert!(!is_same_run("4f2a", &state("active", "9c1e")));
        assert!(!is_same_run("4f2a", &state("deactivating", "4f2a")));
        assert!(!is_same_run("4f2a", &state("inactive", "")));
    }

    #[test]
    fn a_repository_that_cannot_be_listed_leaves_the_others_reconciled() {
        let host = host_fixture();
        let process = systemd(&running("4f2a"));

        let error = restart_unregistered_from(&process, &host, |repository| {
            if repository == "octocat/kithara" {
                anyhow::bail!("GitHub refused to list runners: 502 Bad Gateway");
            }
            Ok(Vec::new())
        })
        .expect_err("one repository failed");

        assert!(error.to_string().contains("octocat/kithara"), "{error}");
        let hubot = host
            .runners
            .iter()
            .find(|runner| runner.name == "kithara-ci-hubot")
            .expect("the hubot runner");
        assert_eq!(systemctl(process, "restart"), [hubot.service()]);
    }

    #[test]
    fn gitlab_workers_are_not_reconciled_against_github() {
        let process = systemd(&running("4f2a"));

        restart_unregistered_from(&process, &gitlab_fixture(), |_| {
            panic!("GitLab workers hold no GitHub registration")
        })
        .expect("no GitHub runners");

        assert!(systemctl(process, "show").is_empty());
    }

    #[test]
    fn registrations_are_read_from_every_page_and_a_refusal_fails() {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("a local server");
        let endpoint = format!("http://{}/runners", server.server_addr());
        let responder = std::thread::spawn(move || {
            let mut requested = Vec::new();
            for _ in 0..3 {
                let request = server
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("a request")
                    .expect("a request in time");
                requested.push(request.url().to_owned());
                let page = |first: usize, count: usize| {
                    let runners = (first..first + count)
                        .map(|id| {
                            serde_json::json!({
                                "id": id,
                                "name": format!("runner-{id}"),
                                "status": "online",
                                "busy": false,
                            })
                        })
                        .collect::<Vec<_>>();
                    serde_json::json!({"total_count": 101, "runners": runners}).to_string()
                };
                let response = match requested.len() {
                    1 => tiny_http::Response::from_string(page(0, 100)),
                    2 => tiny_http::Response::from_string(page(100, 1)),
                    _ => tiny_http::Response::from_string("").with_status_code(502),
                };
                request.respond(response).expect("a response");
            }
            requested
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .expect("a client");

        let listed = registrations(&client, &endpoint).expect("two pages");
        let refused = registrations(&client, &endpoint);

        assert_eq!(listed.len(), 101);
        assert_eq!(listed[100].name, "runner-100");
        assert!(refused.is_err());
        assert_eq!(
            responder.join().expect("the server"),
            [
                "/runners?per_page=100&page=1",
                "/runners?per_page=100&page=2",
                "/runners?per_page=100&page=1",
            ]
        );
    }
}
