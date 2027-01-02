bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub struct ResamplerCapabilities: u32 {
        const FIXED_RATIO = 1 << 0;
        const VARIABLE_RATIO = 1 << 1;
        const RATIO_GLIDE = 1 << 2;
        const REALTIME_SAFE = 1 << 3;
        const REPORTS_LATENCY = 1 << 4;
        const STANDALONE = 1 << 5;
    }
}

/// Internal dither state reported by a resampler backend.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum BackendDither {
    /// The backend applies no internal dither or disables it.
    #[default]
    Disabled,
    /// The backend applies internal dither during output quantization.
    Active,
    /// The backend cannot confirm that internal dither is disabled.
    Unverified,
}

/// Route policy for internal resampler dither.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum DitherRoute {
    /// Internal resampler dither is forbidden on this route.
    #[default]
    Forbidden,
    /// Dither belongs at the device edge, not in the resampler.
    DeviceEdge,
    /// Internal resampler dither is allowed on this route.
    Allowed,
}

impl DitherRoute {
    /// Return whether this route allows internal resampler dither.
    #[must_use]
    pub const fn allows_internal_dither(self) -> bool {
        matches!(self, Self::Allowed)
    }
}
