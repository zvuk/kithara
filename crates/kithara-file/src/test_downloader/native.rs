use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::{CancelToken, tokio::runtime::Handle};

use crate::test_pools::pools;

/// Test downloader whose loop runs on the calling test's Tokio runtime.
pub(crate) fn downloader(cancel: CancelToken) -> Downloader {
    let client = HttpClient::new(NetOptions::default(), pools(), cancel);
    Downloader::new(
        DownloaderConfig::for_client(client)
            .runtime(Handle::current())
            .build(),
    )
}
