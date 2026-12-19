use super::AudioPlayer;
use crate::types::FfiInterruptionKind;

/// Platform audio-session signals the player answers: interruptions.
#[cfg_attr(all(feature = "uniffi", not(target_arch = "wasm32")), uniffi::export)]
impl AudioPlayer {
    /// Notify the native player that the platform interrupted, or released,
    /// the audio output.
    ///
    /// An interruption stops output below the engine, halting audio callbacks
    /// and freezing published values. Reporting it here keeps playback state
    /// honest while silent. Resuming output arrives as a route change,
    /// `notify_audio_route_changed`.
    pub fn notify_interruption(&self, kind: FfiInterruptionKind) {
        self.inner.notify_interruption(kind.into());
    }
}
