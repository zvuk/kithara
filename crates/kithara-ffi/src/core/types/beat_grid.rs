use std::collections::HashMap;

use kithara::events::TrackId;

/// Encoding of an external prepared synchronization document.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiBeatGridFormat {
    TrackAnalysisBinary,
    BeatGridJson,
}

/// A prepared grid supplied independently of the audio credentials.
#[derive(Clone, Debug)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiBeatGridSource {
    File {
        path: String,
        format: FfiBeatGridFormat,
    },
    Url {
        url: String,
        format: FfiBeatGridFormat,
        headers: HashMap<String, String>,
    },
    Json {
        value: String,
    },
}

/// Only On and Correcting confirm playback of the synchronized program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiSyncStatus {
    Off,
    On,
    WaitingForGrid,
    Unsyncable,
    Correcting,
    Preparing,
    Scheduled,
}

/// Synchronization of one physical queue occurrence.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
pub struct FfiTrackSync {
    pub item: TrackId,
    pub status: FfiSyncStatus,
    pub reason: Option<String>,
}

/// The linked deck's intent and actual track states from one owner pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
pub struct FfiSyncSnapshot {
    pub requested: bool,
    pub key_lock: Option<bool>,
    pub tracks: Vec<FfiTrackSync>,
}
