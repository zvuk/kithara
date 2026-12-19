use kithara::platform::time::Duration;

/// One step in a user-simulation scenario. Each variant maps to one
/// observable `Queue` mutation. The harness applies it and checks invariants
/// from the robustness plan ("Understanding Lock"):
/// - no panic or hang in budget;
/// - seek position advanced;
/// - track flips only on real EOF;
/// - codec preserved across quality switches.
///
/// Ratios (0..1) replace absolute seconds. One sequence works across short
/// HLS fixtures, longer MP3 assets, and prod tracks of unknown length.
#[derive(Clone, Debug)]
pub enum Action {
    /// Seek to `ratio * duration`. `ratio` in `0.0..0.95` -
    /// stays clear of the near-end window covered by `SeekNearEnd`.
    SeekRatio(f64),
    /// Seek into the last 5 % of the track (`0.95..0.99`).
    /// Bug #7 (crash near end) lives here.
    SeekNearEnd(f64),
    /// `select(tracks()[idx], Transition::None)`.
    SelectAt(usize),
    /// `current_abr_handle().set_mode(Manual(idx))`.
    SetQuality(usize),
    /// `current_abr_handle().set_mode(Auto(None))`.
    QualityAuto,
    /// `pause()`.
    Pause,
    /// `play()`.
    Resume,
    /// Advance the playhead by `at_least` of audio, rendering it rather than
    /// waiting out the same wall-clock duration. Asserts the reported position
    /// really advances - Bug #6 (silent hang after backward-seek) lives here.
    RenderFor(Duration),
}

impl Action {
    /// Short label used in panic messages and decision logs so a failing
    /// scenario is greppable without paging through the Action enum.
    pub fn label(&self) -> String {
        match self {
            Self::SeekRatio(r) => format!("SeekRatio({r:.3})"),
            Self::SeekNearEnd(r) => format!("SeekNearEnd({r:.3})"),
            Self::SelectAt(i) => format!("SelectAt({i})"),
            Self::SetQuality(i) => format!("SetQuality({i})"),
            Self::QualityAuto => "QualityAuto".into(),
            Self::Pause => "Pause".into(),
            Self::Resume => "Resume".into(),
            Self::RenderFor(d) => format!("RenderFor({}ms)", d.as_millis()),
        }
    }
}
