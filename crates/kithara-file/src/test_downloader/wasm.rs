use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::CancelToken;

use crate::test_pools::pools;

/// Test downloader whose loop runs on its own Web Worker.
pub(crate) fn downloader(cancel: CancelToken) -> Downloader {
    let client = HttpClient::new(NetOptions::default(), pools(), cancel);
    Downloader::new(DownloaderConfig::for_client(client).build())
}
