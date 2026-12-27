use bitflags::bitflags;

bitflags! {
    /// Which artifacts one pass is opened to produce.
    ///
    /// A caller holding a prepared artifact asks for the rest. Enabled
    /// analyzers never change, only what this pass produces. The pass reports
    /// the fingerprint of what it produced, so a narrowed result never looks full.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct AnalysisDemand: u8 {
        /// A beat artifact is asked for.
        const BEAT = 1 << 0;
        /// A waveform is asked for.
        const WAVEFORM = 1 << 1;
        /// A key estimate is asked for.
        const KEY = 1 << 2;
        /// A source-addressed energy map is asked for.
        const ENERGY = 1 << 3;
        /// A gated loudness summary is asked for.
        const LOUDNESS = 1 << 4;
        /// Unweighted local peak and RMS blocks are asked for.
        const LOCAL_PEAK_RMS = 1 << 5;
    }
}

impl AnalysisDemand {
    /// Everything the configuration can produce.
    pub const ALL: Self = Self::all();

    /// Whether a beat artifact is asked for.
    #[must_use]
    pub const fn beat(self) -> bool {
        self.contains(Self::BEAT)
    }

    /// Whether an energy map is asked for.
    #[must_use]
    pub const fn energy(self) -> bool {
        self.contains(Self::ENERGY)
    }

    /// Whether a key estimate is asked for.
    #[must_use]
    pub const fn key(self) -> bool {
        self.contains(Self::KEY)
    }

    /// Whether a loudness summary is asked for.
    #[must_use]
    pub const fn loudness(self) -> bool {
        self.contains(Self::LOUDNESS)
    }

    /// Whether local peak and RMS blocks are asked for.
    #[must_use]
    pub const fn local_peak_rms(self) -> bool {
        self.contains(Self::LOCAL_PEAK_RMS)
    }

    /// Whether a waveform is asked for.
    #[must_use]
    pub const fn waveform(self) -> bool {
        self.contains(Self::WAVEFORM)
    }
}

impl Default for AnalysisDemand {
    fn default() -> Self {
        Self::ALL
    }
}
