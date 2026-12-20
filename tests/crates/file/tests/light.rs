#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod early_stream_close;
mod file_source;
mod html_error_cleanup;
mod injected_downloader;
mod progressive_mp3_range_seek;
mod resume_stall_budget;
mod seek_issues_range_request;
mod shared_download;

mod cache_commit_grows;
