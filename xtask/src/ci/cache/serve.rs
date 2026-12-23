use std::{
    convert::Infallible,
    path::{Path, PathBuf},
    process::{Child, Command},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Args;
use reqwest::blocking::Client;
use tiny_http::Server;
use tracing::info;

use super::{
    evict::{self, Evictor},
    provision,
};
use crate::{
    child::{self, Cancel},
    consts,
};

#[derive(Debug, Args)]
pub(super) struct ServeArgs {
    /// Persistent service directory containing config, data and client credentials.
    #[arg(long, default_value = "/")]
    root: PathBuf,
}

/// Runs the full cache stack in one process tree: store, setup, and evictor.
/// The evictor listens for the audit log before the store starts, because the
/// store gives up on an unreachable startup webhook.
pub(super) fn run(args: &ServeArgs) -> Result<()> {
    ensure!(
        args.root.is_absolute(),
        "cache service root must be absolute"
    );
    let cancel = Cancel::install()?;
    let config = args.root.join("config");
    provision::prepare(&args.root)?;
    let buckets = evict::buckets()?;
    let audit = Server::http(consts::EVICT_LISTEN)
        .map_err(|error| anyhow!("listen for the store's audit log: {error}"))?;
    let evictor = Evictor::listen(audit, buckets, config);
    let mut store = child::spawn(&mut server(&args.root))?;
    let ready_url = format!("{}/health/ready", consts::CACHE_STORE_URL);
    if let Err(error) = ready(&mut store, &ready_url, &cancel)
        .and_then(|()| provision::initialize(&args.root, &cancel))
    {
        return Err(match child::terminate(&mut store, consts::GRACE) {
            Ok(_) => error,
            Err(stop) => error.context(stop),
        });
    }
    watch(&mut store, thread::spawn(|| evictor.run()), &cancel)
}

fn server(root: &Path) -> Command {
    let mut command = Command::new("rustfs");
    command
        .arg("server")
        .arg(root.join("data"))
        .env("RUSTFS_ACCESS_KEY_FILE", root.join("config/admin-user"))
        .env("RUSTFS_SECRET_KEY_FILE", root.join("config/admin-password"))
        .env("RUSTFS_AUDIT_ENABLE", "true")
        .env("RUSTFS_AUDIT_WEBHOOK_ENABLE_RECENCY", "on")
        .env(
            "RUSTFS_AUDIT_WEBHOOK_ENDPOINT_RECENCY",
            "http://127.0.0.1:9180/",
        )
        .env("RUSTFS_AUDIT_WEBHOOK_QUEUE_DIR_RECENCY", root.join("audit"))
        .env("RUSTFS_AUDIT_WEBHOOK_QUEUE_LIMIT_RECENCY", "20000")
        .env("RUSTFS_OUTBOUND_ALLOW_ORIGINS", "http://127.0.0.1:9180")
        // Shared CI disks stall listing walks at the store default of 5 s.
        // The high-latency profile raises that stall budget to 60 s.
        .env("RUSTFS_DRIVE_TIMEOUT_PROFILE", "high_latency");
    command
}

/// Waits until the store answers ready: the setup that follows talks to it.
fn ready(store: &mut Child, url: &str, cancel: &Cancel) -> Result<()> {
    let client = Client::builder()
        .timeout(consts::CACHE_READY_REQUEST)
        .build()
        .context("building the readiness client")?;
    loop {
        child::check(Some(cancel))?;
        if let Some(status) = store.try_wait().context("waiting on the store")? {
            bail!("the store exited with {status} before it was ready");
        }
        if client
            .get(url)
            .send()
            .is_ok_and(|response| response.status().is_success())
        {
            return Ok(());
        }
        thread::sleep(consts::CACHE_READY_POLL);
    }
}

/// Keeps the stack up until a stop signal, the store's exit or the evictor's
/// end. A stop signal is a clean end; the store stops with the evictor, and
/// the stack with the store.
fn watch(
    store: &mut Child,
    evictor: JoinHandle<Result<Infallible>>,
    cancel: &Cancel,
) -> Result<()> {
    loop {
        if let Err(signal) = child::check(Some(cancel)) {
            let status = child::terminate(store, consts::GRACE)?;
            info!(reason = %signal, %status, "the store stopped");
            return Ok(());
        }
        if let Some(status) = store.try_wait().context("waiting on the store")? {
            bail!("the store exited with {status}");
        }
        if evictor.is_finished() {
            let error = match evictor.join() {
                Ok(Ok(never)) => match never {},
                Ok(Err(error)) => error,
                Err(_) => anyhow!("the evictor panicked"),
            };
            let status = child::terminate(store, consts::GRACE)?;
            info!(%status, "the store stopped");
            return Err(error.context("the evictor stopped"));
        }
        thread::sleep(consts::CHILD_POLL);
    }
}
