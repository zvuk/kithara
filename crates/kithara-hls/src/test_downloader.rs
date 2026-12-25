use kithara_download::Downloader;
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::CancelToken;

/// A downloader for tests, its download loop bound to the runtime of the test
/// that builds it.
pub(crate) fn downloader(cancel: CancelToken) -> Downloader {
    downloader_with_options(NetOptions::default(), cancel)
}

pub(crate) fn downloader_with_options(options: NetOptions, cancel: CancelToken) -> Downloader {
    Downloader::new(platform::config(options, cancel))
}

fn client(options: NetOptions, cancel: CancelToken) -> HttpClient {
    HttpClient::new(options, crate::test_pools::pools(), cancel)
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_download::DownloaderConfig;
    use kithara_net::NetOptions;
    use kithara_platform::{CancelToken, tokio::runtime::Handle};

    use super::client;

    pub(super) fn config(options: NetOptions, cancel: CancelToken) -> DownloaderConfig {
        DownloaderConfig::for_client(client(options, cancel))
            .runtime(Handle::current())
            .build()
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_download::DownloaderConfig;
    use kithara_net::NetOptions;
    use kithara_platform::CancelToken;

    use super::client;

    pub(super) fn config(options: NetOptions, cancel: CancelToken) -> DownloaderConfig {
        DownloaderConfig::for_client(client(options, cancel)).build()
    }
}
