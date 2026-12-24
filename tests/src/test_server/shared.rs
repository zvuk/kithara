use std::{sync::OnceLock, thread};

use kithara::platform::{sync::Arc, tokio::runtime::Builder as RuntimeBuilder};
use kithara_test_utils::TestHttpServer;
use url::Url;

use crate::test_server_state::TestServerState;

/// Process-global test server on a dedicated runtime thread.
pub(crate) struct SharedTestServer {
    pub(crate) base_url: Url,
    pub(crate) state: Arc<TestServerState>,
}

static SHARED: OnceLock<SharedTestServer> = OnceLock::new();

pub(crate) fn shared() -> &'static SharedTestServer {
    SHARED.get_or_init(|| {
        // Process-wide server setup is not real-time audio work.
        let _permit = kithara_test_utils::no_block::permit();
        let state = TestServerState::new();
        let state_for_thread = Arc::clone(&state);
        let (tx, rx) = std::sync::mpsc::channel::<Url>();
        thread::Builder::new()
            .name("kithara-shared-test-server".into())
            .spawn(move || {
                let rt = RuntimeBuilder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build shared-server runtime");
                rt.block_on(async move {
                    // Bind on real time so retries cannot deadlock on the frozen virtual clock;
                    // drop scope before serving so request throttles stay virtual.
                    let base_url = {
                        let _real = kithara::platform::flash::flash_real();
                        router_base_url_on_runtime(state_for_thread).await
                    };
                    tx.send(base_url).expect("send shared server base url");
                    std::future::pending::<()>().await;
                });
            })
            .expect("spawn shared test server thread");
        let base_url = rx.recv().expect("shared server failed to start");
        SharedTestServer { base_url, state }
    })
}

/// Binds on `127.0.0.1:0` with a detached serve task for the process lifetime.
async fn router_base_url_on_runtime(state: Arc<TestServerState>) -> Url {
    let router = crate::test_server::router(state);
    let server = TestHttpServer::new(router).await;
    let url = server.base_url().clone();
    std::mem::forget(server);
    url
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kithara;

    #[kithara::test(tokio)]
    async fn shared_server_is_one_instance_and_serves_health() {
        let a = shared().base_url.clone();
        let b = shared().base_url.clone();
        assert_eq!(a, b, "shared() must return the same server across calls");

        let resp = reqwest::get(a.join("/health").unwrap()).await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "ok");
    }
}
