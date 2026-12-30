//! A local axum HTTP server bound to a free loopback port for one test.

use std::{
    future::{Future, IntoFuture, poll_fn},
    io, net,
    pin::pin,
    task::Poll,
};

use axum::{Router, serve::ListenerExt};
use kithara_platform::{
    time::{Duration, sleep as tokio_sleep},
    tokio::{
        net::TcpListener,
        sync::{oneshot, watch},
        task::spawn,
    },
};
use url::Url;

/// A free loopback port for a child process that binds its own listener and
/// takes the port as an argument.
///
/// # Errors
///
/// Returns the error when no loopback port can be bound.
pub fn free_loopback_port() -> io::Result<u16> {
    Ok(net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Lightweight HTTP test server wrapper.
pub struct TestHttpServer {
    shutdown_tx: Option<oneshot::Sender<()>>,
    done_rx: watch::Receiver<bool>,
    base_url: Url,
}

impl TestHttpServer {
    /// Spawn `router` on a random localhost port.
    ///
    /// # Panics
    ///
    /// Panics if listener bind or URL parsing fails.
    pub async fn new(router: Router) -> Self {
        Self::bind("127.0.0.1:0", router).await
    }

    #[must_use]
    pub const fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Spawn `router` on the given address (for example `"127.0.0.1:3444"`).
    ///
    /// # Panics
    ///
    /// Panics if listener bind or URL parsing fails.
    pub async fn bind(addr: &str, router: Router) -> Self {
        const BIND_RETRIES: usize = 25;
        const BIND_RETRY_DELAY_MS: u64 = 40;

        let mut attempts = 0usize;
        let listener = loop {
            match TcpListener::bind(addr).await {
                Ok(listener) => break listener,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied
                            | io::ErrorKind::AddrInUse
                            | io::ErrorKind::AddrNotAvailable
                    ) =>
                {
                    attempts = attempts.saturating_add(1);
                    if attempts >= BIND_RETRIES {
                        panic!("bind test HTTP listener after retries: {error}");
                    }
                }
                Err(error) => panic!("bind test HTTP listener: {error}"),
            }

            tokio_sleep(Duration::from_millis(BIND_RETRY_DELAY_MS)).await;
        };
        let addr = listener
            .local_addr()
            .expect("read test listener local addr");

        let listener = listener.tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (done_tx, done_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let server = axum::serve(listener, router)
            .with_graceful_shutdown(async {
                shutdown_rx.await.ok();
            })
            .into_future();

        spawn(async move {
            let mut server = pin!(server);
            let mut ready_tx = Some(ready_tx);
            poll_fn(|cx| {
                let poll = server.as_mut().poll(cx);
                if matches!(poll, Poll::Pending)
                    && let Some(ready_tx) = ready_tx.take()
                {
                    ready_tx.send(()).ok();
                }
                poll
            })
            .await
            .expect("run test HTTP server");
            let _ = done_tx.send(true);
        });

        ready_rx
            .await
            .expect("BUG: test HTTP server readiness signal");

        Self {
            done_rx,
            base_url: Url::parse(&format!("http://{}", addr)).expect("parse base URL"),
            shutdown_tx: Some(shutdown_tx),
        }
    }

    pub async fn completion(&mut self) {
        while !*self.done_rx.borrow_and_update() {
            if self.done_rx.changed().await.is_err() {
                break;
            }
        }
    }

    /// # Panics
    /// Panics if URL join fails.
    #[must_use]
    pub fn url(&self, path: &str) -> Url {
        self.base_url.join(path).expect("join server URL path")
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        if let Some(shutdown_tx) = self.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::get};
    use kithara_platform::{
        time::Instant,
        tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpStream,
        },
    };

    use super::*;
    use crate::kithara;

    #[kithara::test(native, tokio)]
    async fn a_new_server_answers_once_its_listener_is_bound() {
        let started = Instant::now();
        let server = TestHttpServer::new(Router::new().route("/", get(|| async { "ok" }))).await;
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "a bound listener accepts at once, so startup adds no settling delay"
        );

        let address = server
            .base_url()
            .socket_addrs(|| None)
            .expect("server address");
        let mut stream = TcpStream::connect(address[0]).await.expect("connect");
        stream
            .write_all(b"GET / HTTP/1.0\r\n\r\n")
            .await
            .expect("send request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read response");
        assert!(response.starts_with("HTTP/1.0 200"), "{response}");
        assert!(response.ends_with("ok"), "{response}");
    }
}
