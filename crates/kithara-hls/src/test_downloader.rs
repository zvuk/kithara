use kithara_download::Downloader;
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::CancelToken;

/// A downloader for tests, its download loop bound to the runtime of the test
/// that builds it.
pub(crate) fn downloader(cancel: CancelToken) -> Downloader {
    Downloader::new(platform::config(cancel))
}

fn client(cancel: CancelToken) -> HttpClient {
    HttpClient::new(NetOptions::default(), crate::test_pools::pools(), cancel)
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_download::DownloaderConfig;
    use kithara_platform::{CancelToken, tokio::runtime::Handle};

    use super::client;

    pub(super) fn config(cancel: CancelToken) -> DownloaderConfig {
        DownloaderConfig::for_client(client(cancel))
            .runtime(Handle::current())
            .build()
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_download::DownloaderConfig;
    use kithara_platform::CancelToken;

    use super::client;

    pub(super) fn config(cancel: CancelToken) -> DownloaderConfig {
        DownloaderConfig::for_client(client(cancel)).build()
    }
}
