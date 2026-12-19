/// Why an artwork could not be drawn.
///
/// Every variant refuses the whole picture, not a single shape. A
/// half-drawn artwork is invalid, and the neutral list refuses lists a
/// backend cannot draw whole.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum LottieError {
    #[error("the requested artwork frame must be finite")]
    InvalidFrame,
    #[error("the frame produces non-finite drawing data")]
    Numeric,
    /// A shape that changes contours already collected rather than adding one.
    ///
    /// Velato reads trims and drops repeaters, so only trims reach this today.
    /// Both are named together because the emitter applies neither.
    #[error("layer {layer:?} modifies its contours after the fact, which this emitter does not do")]
    Modifier { layer: String },
    #[error("layer {layer:?} instances precomposition {name:?}, which the emitter does not enter")]
    Instance { layer: String, name: String },
    #[error("layer {layer:?} carries a mask, which the neutral list clips only by a rectangle")]
    Mask { layer: String },
    #[error("layer {layer:?} is matted by another, which is a blend the list has no word for")]
    Matte { layer: String },
    /// A brush this list has no word for: a picture, a ramp swept around a
    /// point, or one running between two circles.
    ///
    /// Velato builds only solids, linear ramps, and single-center radial ramps.
    /// This variant matches the type shape instead of what an artwork can
    /// request today.
    #[error("layer {layer:?} paints with a brush this list has no word for")]
    Brush { layer: String },
    #[error("layer {layer:?} ramps a stroke, and a stroke in this list carries one colour")]
    RampedStroke { layer: String },
    #[error("layer {layer:?} has a ramp this list refuses: {source}")]
    Ramp {
        layer: String,
        source: kithara_ui_draw::StopsError,
    },
    #[error("layer {layer:?} limits its miter, which this list's pen leaves to the backend")]
    MiteredStroke { layer: String },
    #[error("layer {layer:?} blends with what is under it, which this list draws over instead")]
    Blend { layer: String },
}

/// Why caller-owned artwork could not be admitted before rendering.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArtworkError {
    #[error("artwork cannot emit a valid frame: {source}")]
    Emit {
        #[from]
        source: LottieError,
    },
    #[error("invalid Lottie JSON: {source}")]
    Parse {
        #[from]
        source: velato::Error,
    },
    #[error("artwork exceeds the {kind} limit of {max}")]
    Limit { kind: &'static str, max: usize },
    #[error("{path}: unsupported {feature}")]
    Unsupported { path: String, feature: &'static str },
    #[error("{path}: {reason}")]
    Invalid { path: String, reason: &'static str },
}
