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

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
        sync::mpsc,
    };

    use anyhow::anyhow;
    use signal_hook::{consts::signal::SIGTERM, low_level};
    use tiny_http::{Response, Server};

    use super::*;
    use crate::testing::signals;

    /// A store that says it is up, and stops cleanly when asked.
    fn store(then: &str) -> Child {
        let mut store = child::spawn(
            Command::new("sh")
                .args(["-c", &format!("trap 'exit 0' TERM; echo up; {then}")])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        )
        .expect("the stand-in store starts");
        let mut line = String::new();
        BufReader::new(store.stdout.take().expect("the store's output is piped"))
            .read_line(&mut line)
            .expect("the stand-in store says it is up");
        assert_eq!(line, "up\n");
        store
    }

    /// A store that serves until it is asked to stop.
    fn serving() -> Child {
        store("read _")
    }

    fn evicting() -> (mpsc::Sender<()>, JoinHandle<Result<Infallible>>) {
        let (held, released) = mpsc::channel();
        let task = thread::spawn(move || {
            let _ = released.recv();
            Err(anyhow!("test evictor released"))
        });
        (held, task)
    }

    fn ready_url(server: &Server) -> String {
        format!("http://{}/health/ready", server.server_addr())
    }

    #[test]
    fn a_stop_signal_asks_the_store_to_stop_and_ends_the_stack_cleanly() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let mut store = serving();
        let (_held, evictor) = evicting();

        low_level::raise(SIGTERM).unwrap();
        watch(&mut store, evictor, &cancel).expect("a stop signal is a clean end");

        let status = store
            .try_wait()
            .unwrap()
            .expect("the store outlived the stack");
        assert_eq!(status.code(), Some(0), "the store was killed: {status}");
    }

    #[test]
    fn the_stack_ends_with_the_store() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let mut store = store("exit 3");
        let (_held, evictor) = evicting();

        let error = watch(&mut store, evictor, &cancel).expect_err("the store is gone");

        assert!(error.to_string().contains("store exited"), "{error:#}");
    }

    #[test]
    fn the_store_stops_with_the_evictor() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let mut store = serving();
        let evictor = thread::spawn(|| Err(anyhow!("the audit log receiver stopped")));

        let error = watch(&mut store, evictor, &cancel).expect_err("the evictor is gone");

        assert!(
            format!("{error:#}").contains("the audit log receiver stopped"),
            "{error:#}"
        );
        let status = store
            .try_wait()
            .unwrap()
            .expect("the store outlived the stack");
        assert_eq!(status.code(), Some(0), "the store was killed: {status}");
    }

    #[test]
    fn the_store_stops_when_the_evictor_panics() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let mut store = serving();
        let evictor = thread::spawn(|| panic!("the evictor panicked"));

        let error = watch(&mut store, evictor, &cancel).expect_err("the evictor is gone");

        assert!(
            format!("{error:#}").contains("the evictor panicked"),
            "{error:#}"
        );
        let status = store
            .try_wait()
            .unwrap()
            .expect("the store outlived the stack");
        assert_eq!(status.code(), Some(0), "the store was killed: {status}");
    }

    #[test]
    fn the_store_is_ready_once_it_answers_ready() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = ready_url(&server);
        let replies = thread::spawn(move || {
            for code in [503, 200] {
                let request = server
                    .recv_timeout(consts::GRACE)
                    .unwrap()
                    .expect("readiness must retry after a refused response");
                request.respond(Response::empty(code)).unwrap();
            }
        });
        let mut store = serving();

        let outcome = ready(&mut store, &url, &cancel);

        child::terminate(&mut store, consts::GRACE).unwrap();
        outcome.expect("the store answered ready");
        replies.join().unwrap();
    }

    #[test]
    fn a_store_that_exits_while_starting_ends_the_start() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = ready_url(&server);
        let mut store = store("exit 5");
        store.wait().unwrap();

        let error = ready(&mut store, &url, &cancel).expect_err("the store is gone");

        assert!(error.to_string().contains("store exited"), "{error:#}");
    }

    #[test]
    fn the_wait_for_the_store_is_given_up_on_a_stop_signal() {
        let _signals = signals();
        let cancel = Cancel::install().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let url = ready_url(&server);
        let mut store = serving();

        low_level::raise(SIGTERM).unwrap();
        let outcome = ready(&mut store, &url, &cancel);

        child::terminate(&mut store, consts::GRACE).unwrap();
        assert!(outcome.is_err(), "the start went on past a stop signal");
    }
}
