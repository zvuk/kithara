use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use tracing::info;

use super::{client::provisioned_environment, required};
use crate::{
    child::{self, Cancel},
    ci::host::mac::{read_secret, write_secure},
    consts,
};

fn secret(path: &Path) -> Result<String> {
    let mut bytes = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let value = hex::encode(bytes);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(value.as_bytes())?;
            Ok(value)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => read_secret(path),
        Err(error) => Err(error).context("create cache credential"),
    }
}

pub(super) fn prepare(service_root: &Path) -> Result<()> {
    for directory in ["config", "data", "clients", "audit"] {
        fs::create_dir_all(service_root.join(directory))?;
    }
    let root = service_root.join("config");
    if !root.join("admin-user").exists() {
        write_secure(&root.join("admin-user"), "kithara-cache-admin")?;
    }
    secret(&root.join("admin-password"))?;
    Ok(())
}

/// Runs one administration step; a stop signal ends it and the setup.
fn rc(program: &Path, arguments: &[&str], cancel: &Cancel) -> Result<()> {
    let status = child::run(
        Command::new(program)
            .args(arguments)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
        Some(cancel),
    )
    .context("cache administration client")?;
    // Arguments and client diagnostics can include credentials.
    ensure!(
        status.success(),
        "cache administration operation failed: {status}"
    );
    Ok(())
}

/// The bytes a scope's bucket is allowed, which is not one number for the
/// fleet.
///
/// The trusted scope holds shared layers, while review scopes hold branch
/// outputs. Hand-sized buckets differed (200 and 800 `GiB` against a 50 `GiB`
/// default), so one `CACHE_BUCKET_QUOTA` flattened them. Each scope can name
/// its own quota; otherwise it uses the shared value.
pub(super) fn scope_quota(scope: &str, shared: &str) -> Result<u64> {
    let named = format!(
        "CACHE_BUCKET_QUOTA_{}",
        scope.to_ascii_uppercase().replace('-', "_")
    );
    let value = env::var(&named).unwrap_or_else(|_| shared.to_owned());
    size(&value).with_context(|| format!("the quota of the {scope} scope"))
}

/// A size as the host writes it, in binary units alone, so one size cannot be
/// read two ways.
fn size(value: &str) -> Result<u64> {
    let count = value.trim_end_matches(|character: char| character.is_ascii_alphabetic());
    let shift = match &value[count.len()..] {
        "KiB" => 10,
        "MiB" => 20,
        "GiB" => 30,
        "TiB" => 40,
        _ => bail!("{value} is not a whole number of KiB, MiB, GiB or TiB"),
    };
    ensure!(
        !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()),
        "{value} is not a whole number of KiB, MiB, GiB or TiB"
    );
    let bytes = count
        .parse::<u64>()?
        .checked_mul(1 << shift)
        .with_context(|| format!("{value} does not fit in 64 bits"))?;
    // The evictor would keep nothing at all.
    ensure!(bytes > 0, "a quota of {value} leaves the bucket no room");
    Ok(bytes)
}

pub(in crate::ci) fn scope_bucket(scope: &str) -> Result<String> {
    ensure!(
        !scope.is_empty()
            && scope.len() <= 48
            && scope.ends_with(|character: char| character.is_ascii_alphanumeric())
            && scope
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
        "cache scope must contain 1..48 lowercase letters, digits or hyphens and end in a letter or digit"
    );
    Ok(format!("kithara-{scope}"))
}

pub(super) fn initialize(service_root: &Path, cancel: &Cancel) -> Result<()> {
    let scopes = required("CACHE_SCOPES")?;
    let endpoint = required("CACHE_CLIENT_ENDPOINT")?;
    let uid = required("CACHE_CLIENT_UID")?.parse::<u32>()?;
    let url = reqwest::Url::parse(&endpoint)?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && !endpoint.chars().any(char::is_whitespace),
        "cache endpoint must be an HTTP URL without whitespace"
    );
    let scopes = scopes
        .split_whitespace()
        .map(|scope| {
            scope_bucket(scope)?;
            Ok(scope)
        })
        .collect::<Result<Vec<_>>>()?;
    let program = Path::new("rc");
    let root = service_root.join("config");
    rc(
        program,
        &[
            "alias",
            "set",
            "--",
            "ci",
            consts::CACHE_STORE_URL,
            &read_secret(&root.join("admin-user"))?,
            &read_secret(&root.join("admin-password"))?,
        ],
        cancel,
    )?;
    rc(
        program,
        &[
            "bucket",
            "create",
            "--ignore-existing",
            &format!("ci/{}", consts::RECENCY_BUCKET),
        ],
        cancel,
    )?;
    for scope in scopes {
        initialize_scope(
            program,
            &service_root.join("clients"),
            scope,
            &endpoint,
            uid,
            cancel,
        )?;
    }
    Ok(())
}

fn initialize_scope(
    program: &Path,
    clients: &Path,
    scope: &str,
    endpoint: &str,
    uid: u32,
    cancel: &Cancel,
) -> Result<()> {
    let bucket = scope_bucket(scope)?;
    let directory = clients.join(scope);
    fs::create_dir_all(&directory)?;
    let key = secret(&directory.join("access-key"))?;
    let password = secret(&directory.join("secret-key"))?;
    initialize_bucket(program, &format!("ci/{bucket}"), cancel)?;
    rc(
        program,
        &["admin", "user", "add", "ci", &key, &password],
        cancel,
    )?;
    let mut policy_file = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&mut policy_file, &policy(&bucket))?;
    rc(
        program,
        &[
            "admin",
            "policy",
            "create",
            "ci",
            &bucket,
            policy_file
                .path()
                .to_str()
                .context("cache policy path must be UTF-8")?,
        ],
        cancel,
    )?;
    rc(
        program,
        &["admin", "policy", "attach", "ci", &bucket, "--user", &key],
        cancel,
    )?;
    write_environment(&directory, &bucket, endpoint, &key, &password)?;
    let status = child::run(
        Command::new("chown")
            .args(["-R", &uid.to_string()])
            .arg(&directory),
        Some(cancel),
    )?;
    ensure!(status.success(), "cache client ownership failed: {status}");
    info!(%scope, "compiler cache scope initialized");
    Ok(())
}

/// Creates a scope's bucket with retention and no quota. A quota serializes
/// bucket writes on one lock with a five-second timeout, refusing writes under
/// load. The evictor enforces the budget instead.
fn initialize_bucket(program: &Path, destination: &str, cancel: &Cancel) -> Result<()> {
    rc(
        program,
        &["bucket", "create", "--ignore-existing", destination],
        cancel,
    )?;
    rc(program, &["bucket", "quota", "clear", destination], cancel)?;
    let mut lifecycle = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(&mut lifecycle, &retention())?;
    rc(
        program,
        &[
            "bucket",
            "lifecycle",
            "rule",
            "import",
            destination,
            lifecycle
                .path()
                .to_str()
                .context("cache lifecycle path must be UTF-8")?,
        ],
        cancel,
    )
}

/// How long snapshots and replaceable prediction hints live.
///
/// Compiler results have no age rule. Age rules count write time without
/// hit renewal, expiring heavily used old entries first. The evictor enforces
/// quotas by last use instead. Snapshot layers use content keys (target
/// fingerprint, `Cargo.lock`). Objects named by lock files stay valid, avoiding
/// costly daily rebuilds.
/// S3 lifecycle applies the earliest matching expiry, so these prefixes must
/// not overlap.
fn retention() -> serde_json::Value {
    json!({
        "Rules": [
            {
                "ID": "target-snapshots", "Status": "Enabled",
                "Filter": {"Prefix": "target-snapshots/"},
                "Expiration": {"Days": 7}
            },
            {
                "ID": "source-snapshots", "Status": "Enabled",
                "Filter": {"Prefix": "source-snapshots/"},
                "Expiration": {"Days": 30}
            },
            {
                "ID": "kache-predictions", "Status": "Enabled",
                "Filter": {"Prefix": "kache/v3/predictions/"},
                "Expiration": {"Days": 1}
            }
        ]
    })
}

fn policy(bucket: &str) -> serde_json::Value {
    json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Effect": "Allow",
                "Action": ["s3:ListBucket", "s3:GetBucketLocation"],
                "Resource": [format!("arn:aws:s3:::{bucket}")]
            },
            {
                "Effect": "Allow",
                "Action": ["s3:GetObject", "s3:PutObject"],
                "Resource": [format!("arn:aws:s3:::{bucket}/*")]
            }
        ]
    })
}

fn write_environment(
    directory: &Path,
    bucket: &str,
    endpoint: &str,
    key: &str,
    password: &str,
) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    for (name, value) in provisioned_environment(bucket, endpoint, key, password)? {
        writeln!(file, "{name}={value}")?;
    }
    file.persist(directory.join("cache.env"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparing_a_native_service_creates_volumes_and_preserves_its_identity() {
        let directory = tempfile::tempdir().unwrap();
        prepare(directory.path()).unwrap();
        for name in ["config", "data", "clients", "audit"] {
            assert!(directory.path().join(name).is_dir(), "{name}");
        }
        let config = directory.path().join("config");
        let user = read_secret(&config.join("admin-user")).unwrap();
        let password = read_secret(&config.join("admin-password")).unwrap();
        prepare(directory.path()).unwrap();
        assert_eq!(read_secret(&config.join("admin-user")).unwrap(), user);
        assert_eq!(
            read_secret(&config.join("admin-password")).unwrap(),
            password
        );
    }

    /// A stop signal during the setup ends it, so the store is asked to stop
    /// while Docker still waits for it.
    #[cfg(unix)]
    #[test]
    fn the_setup_stops_at_a_stop_signal() {
        let _signals = crate::testing::signals();
        let cancel = Cancel::install().unwrap();

        signal_hook::low_level::raise(signal_hook::consts::signal::SIGTERM).unwrap();
        let error =
            rc(Path::new("rc"), &["alias", "list"], &cancel).expect_err("the setup went on");

        assert!(format!("{error:#}").contains("cancelled"), "{error:#}");
    }

    /// A quota serializes every bucket write on one lock. Writes waiting five
    /// seconds fail, causing ten thousand daily refusals under load. The
    /// evictor enforces the budget instead. Setup clears any old quota.
    #[cfg(unix)]
    #[test]
    fn a_scope_bucket_carries_no_store_quota() {
        let _signals = crate::testing::signals();
        let cancel = Cancel::install().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("rc");
        let log = directory.path().join("log");
        crate::testing::install_script(
            &program,
            &format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        );

        initialize_bucket(&program, "ci/kithara-review", &cancel).unwrap();

        let calls = fs::read_to_string(log).unwrap();
        assert_eq!(
            calls
                .lines()
                .filter(|call| call.contains("quota"))
                .collect::<Vec<_>>(),
            ["bucket quota clear ci/kithara-review"],
            "{calls}"
        );
    }

    /// The evictor deletes only under the compiler-cache prefix. A runner that
    /// drops the prefix writes to bucket root, filling the disk uncollected.
    #[test]
    fn a_provisioned_environment_reaches_the_client_with_its_key_prefix() {
        let directory = tempfile::tempdir().unwrap();
        write_environment(directory.path(), "bucket", "http://cache", "key", "secret").unwrap();

        let environment = super::super::client_environment(&directory.path().join("cache.env"))
            .expect("the client reads what provisioning writes");

        assert_eq!(
            environment.get("SCCACHE_S3_KEY_PREFIX").map(String::as_str),
            Some(consts::SCCACHE_PREFIX)
        );
    }

    /// Scopes were sized apart on the live host. A shared quota would flatten
    /// them on re-initialization. Each scope can set its own quota; others use
    /// the shared value.
    #[test]
    fn a_scope_keeps_the_quota_it_names() {
        // SAFETY: nextest runs each test in its own process.
        unsafe {
            env::set_var("CACHE_BUCKET_QUOTA_REVIEW", "800GiB");
        }

        assert_eq!(scope_quota("review", "50GiB").unwrap(), 800 << 30);
        assert_eq!(scope_quota("trusted", "50GiB").unwrap(), 50 << 30);
    }

    /// `400GB` and `400G` differ across readers, so only binary units are
    /// accepted. Zero would leave no room in the bucket.
    #[test]
    fn a_quota_is_a_whole_number_of_binary_units() {
        assert_eq!(size("400GiB").unwrap(), 400 << 30);
        assert_eq!(size("64MiB").unwrap(), 64 << 20);
        for value in [
            "400GB",
            "400G",
            "400",
            "GiB",
            "+4GiB",
            "4 GiB",
            "0GiB",
            "16777216TiB",
        ] {
            assert!(size(value).is_err(), "{value}");
        }
    }

    #[test]
    fn cache_scope_cannot_escape_its_bucket() {
        for scope in [
            "",
            "../trusted",
            "review/trusted",
            "UPPER",
            "review-",
            "a
b",
        ] {
            assert!(scope_bucket(scope).is_err(), "{scope:?}");
        }
        assert_eq!(scope_bucket("review-1").unwrap(), "kithara-review-1");
    }

    /// Every layer a scope reads, its own default branch writes: the
    /// compiler cache, the target snapshots and the source layer. So a scope's
    /// policy grants its own bucket and nothing of another scope's.
    #[test]
    fn a_scope_is_granted_its_own_bucket_alone() {
        for bucket in ["kithara-review", "kithara-trusted"] {
            let policy = policy(bucket);
            for statement in policy["Statement"].as_array().unwrap() {
                for resource in statement["Resource"].as_array().unwrap() {
                    let resource = resource.as_str().unwrap();
                    assert!(
                        resource == format!("arn:aws:s3:::{bucket}")
                            || resource.starts_with(&format!("arn:aws:s3:::{bucket}/")),
                        "{bucket} is granted {resource}"
                    );
                }
            }
        }
    }

    #[test]
    fn credential_initialization_preserves_existing_values() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("password");
        let original = secret(&path).unwrap();
        assert_eq!(secret(&path).unwrap(), original);
        assert_eq!(original.len(), 64);
    }
}

#[cfg(test)]
mod retention_tests {
    use super::*;

    /// S3 lifecycle uses the earliest matching expiry. An unfiltered rule would
    /// also expire content-keyed source snapshots daily, forcing costly
    /// multi-gigabyte republishes.
    #[test]
    fn each_layer_carries_its_own_retention_and_no_rule_is_unfiltered() {
        let rules = retention();
        let rules = rules["Rules"].as_array().expect("rules");
        assert!(!rules.is_empty());

        for rule in rules {
            let prefix = rule["Filter"]["Prefix"].as_str().expect("prefix");
            assert!(!prefix.is_empty(), "an unfiltered rule governs every layer");
            assert!(prefix.ends_with('/'), "{prefix} must name a whole prefix");
            assert!(rule["Expiration"]["Days"].as_u64().expect("days") > 0);
        }
    }

    /// An age rule measures an entry's write, so it expired first the entries
    /// every build reads. The compiler cache answers to the evictor alone.
    #[test]
    fn no_age_rule_reaches_the_compiler_cache() {
        let compiler = format!("{}/", consts::SCCACHE_PREFIX);
        let rules = retention();

        for rule in rules["Rules"].as_array().expect("rules") {
            let prefix = rule["Filter"]["Prefix"].as_str().expect("prefix");
            assert!(
                !compiler.starts_with(prefix) && !prefix.starts_with(&compiler),
                "{prefix} expires compiler-cache entries by age"
            );
        }
    }

    #[test]
    fn remote_prediction_hints_expire_without_expiring_compiler_results() {
        let policy = retention();
        let rules = policy["Rules"].as_array().unwrap();
        let prediction = rules
            .iter()
            .find(|rule| rule["Filter"]["Prefix"] == "kache/v3/predictions/");
        assert_eq!(
            prediction.map(|rule| &rule["Expiration"]["Days"]),
            Some(&json!(1))
        );
        for prefix in ["kache/v3/manifests/", "kache/v3/packs/"] {
            assert!(
                rules
                    .iter()
                    .all(|rule| !prefix.starts_with(rule["Filter"]["Prefix"].as_str().unwrap()))
            );
        }
    }

    /// The evictor keeps its records beside the scopes. A scope that could
    /// name that bucket would hand the records to a client key and put them
    /// under a quota and eviction.
    #[test]
    fn no_scope_names_the_recency_bucket() {
        let bucket = scope_bucket("a").expect("a valid scope");
        let prefix = bucket
            .strip_suffix('a')
            .expect("a scope ends its bucket name");

        assert!(
            consts::RECENCY_BUCKET
                .strip_prefix(prefix)
                .is_none_or(|scope| scope_bucket(scope).is_err()),
            "{} is a scope's bucket",
            consts::RECENCY_BUCKET
        );
    }
}
