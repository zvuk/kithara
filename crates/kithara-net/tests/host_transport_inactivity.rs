#![cfg(feature = "client-host")]

use kithara_net::{
    HttpClient, NetError, NetOptions, RetryPolicy,
    host::{HostBuffer, HostCall, HostEvents, HostFailure, HostRequest, HostTransport, install},
};
use kithara_platform::{
    sync::{Arc, OnceLock},
    time::Duration,
};
use kithara_test_utils::{bufpool::pools, cancel_token, kithara};
use url::Url;

mod consts {
    use super::Duration;

    pub(super) const INACTIVITY: Duration = Duration::from_millis(300);
}

#[derive(Debug)]
struct Paced;

struct SilentCall {
    _events: HostEvents,
}

impl HostCall for SilentCall {
    fn cancel(&self) {}

    fn read(&self, _buffer: HostBuffer) {}
}

impl HostTransport for Paced {
    fn start(
        &self,
        request: HostRequest,
        events: HostEvents,
    ) -> Result<Box<dyn HostCall>, HostFailure> {
        assert_eq!(request.url.path(), "/silent");
        Ok(Box::new(SilentCall { _events: events }))
    }
}

#[kithara::test(tokio, timeout(Duration::from_secs(2)))]
#[case::silent_get_bytes(false)]
#[case::silent_stream(true)]
async fn host_inactivity_timeout_bounds_silence_not_total_time(#[case] streamed: bool) {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| install(Arc::new(Paced)).expect("the binary installs one transport"));
    let options = NetOptions::builder()
        .inactivity_timeout(consts::INACTIVITY)
        .retry_policy(RetryPolicy::builder().max_retries(0).build())
        .build();
    let client = HttpClient::new(options, pools(), cancel_token());
    let url = Url::parse("http://127.0.0.1/silent").expect("fixture URL");
    let error = if streamed {
        client
            .stream(url, None)
            .await
            .err()
            .expect("silent headers fail")
    } else {
        client
            .get_bytes(url, None)
            .await
            .expect_err("silent headers fail")
    };
    assert!(matches!(error, NetError::Timeout), "got {error:?}");
}
