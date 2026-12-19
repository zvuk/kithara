//! Each family gates itself at the head of its own file.
//! A disabled family registers nothing, so the build script materializes nothing.

mod encoded;
mod hls;
mod hls_inputs;
mod hls_variants;
mod library;
mod packaged;
mod pcm;
mod remote;
mod rhythm;
mod signal;
mod signal_profiles;
mod tones;

mod wav;
