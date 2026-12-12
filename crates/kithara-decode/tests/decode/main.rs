#![forbid(unsafe_code)]

mod decoder_tests;
mod default_backend_tests;
mod factory_tests;
mod protocol_tests;
mod symphonia_seek_stale_duration;
mod timeline_tests;
mod wav_fmt_guard;

#[cfg(any(feature = "symphonia", apple_backend, android_backend))]
mod channel_layout;
