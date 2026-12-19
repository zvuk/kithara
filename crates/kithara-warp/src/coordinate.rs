use std::{cmp::Ordering, marker::PhantomData, num::NonZeroU32};

use kithara_signal::{SessionEpoch, SessionFrame};
use num_traits::cast::ToPrimitive;

use super::BeatGridStamp;

/// A value cannot represent a beat-grid coordinate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum MapCoordinateError {
    /// The supplied coordinate is `NaN` or infinite.
    #[error("coordinate must be finite")]
    NonFinite,
    /// An asset coordinate was below the start of the asset.
    #[error("asset frame must not be negative")]
    NegativeAssetFrame,
    /// An uncertainty was below zero.
    #[error("frame uncertainty must not be negative")]
    NegativeUncertainty,
    /// An integral ordinal cannot be represented exactly as a continuous beat.
    #[error("beat ordinal cannot be represented exactly")]
    InexactBeatOrdinal,
    /// A signed session frame cannot be represented exactly as a scalar.
    #[error("session frame cannot be represented exactly")]
    InexactSessionFrame,
}

pub enum AssetFrameTag {}

pub enum FrameUncertaintyTag {}

/// A continuous frame coordinate in decoded asset-native audio.
pub type AssetFrame = FrameQuantity<AssetFrameTag>;

#[derive_where::derive_where(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
#[repr(transparent)]
pub struct FrameQuantity<Tag>(f64, #[derive_where(skip(Debug))] PhantomData<fn() -> Tag>);

impl<Tag> FrameQuantity<Tag> {
    pub(crate) const ZERO: Self = Self(0.0, PhantomData);

    fn nonnegative(value: f64, negative: MapCoordinateError) -> Result<Self, MapCoordinateError> {
        if !value.is_finite() {
            return Err(MapCoordinateError::NonFinite);
        }
        if value < 0.0 {
            return Err(negative);
        }
        Ok(Self(value, PhantomData))
    }
}

impl<Tag> From<FrameQuantity<Tag>> for f64 {
    fn from(quantity: FrameQuantity<Tag>) -> Self {
        quantity.0
    }
}

impl FrameQuantity<AssetFrameTag> {
    /// Creates a finite, non-negative asset coordinate.
    ///
    /// # Errors
    ///
    /// Returns [`MapCoordinateError`] for a non-finite or negative value.
    pub fn new(value: f64) -> Result<Self, MapCoordinateError> {
        Self::nonnegative(value, MapCoordinateError::NegativeAssetFrame)
    }
}

/// A continuous beat coordinate in one beat grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd, derive_more::Into)]
pub struct Beat(f64);

impl Beat {
    /// Creates a finite beat coordinate. Negative beats are valid.
    ///
    /// # Errors
    ///
    /// Returns [`MapCoordinateError::NonFinite`] for a non-finite value.
    pub const fn new(value: f64) -> Result<Self, MapCoordinateError> {
        if value.is_finite() {
            Ok(Self(value))
        } else {
            Err(MapCoordinateError::NonFinite)
        }
    }
}

/// An exact integral beat identity carried by a sparse marker.
///
/// Ordinal zero is the canonical downbeat for maps using the default meter
/// origin. Pickups so use negative ordinals.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    derive_more::Display,
    derive_more::Into,
)]
#[display("{_0}")]
#[into(i64)]
#[repr(transparent)]
pub struct BeatOrdinal(i64);

impl BeatOrdinal {
    /// Creates an exact musical ordinal. Negative ordinals are valid.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }
}

impl TryFrom<BeatOrdinal> for Beat {
    type Error = MapCoordinateError;

    fn try_from(ordinal: BeatOrdinal) -> Result<Self, Self::Error> {
        let value = ordinal
            .0
            .to_f64()
            .ok_or(MapCoordinateError::InexactBeatOrdinal)?;
        if value.to_i64() == Some(ordinal.0) {
            Ok(Self(value))
        } else {
            Err(MapCoordinateError::InexactBeatOrdinal)
        }
    }
}

/// Maximum absolute error measured in the grid's native frame axis.
pub type FrameUncertainty = FrameQuantity<FrameUncertaintyTag>;

impl FrameQuantity<FrameUncertaintyTag> {
    /// Creates a finite, non-negative uncertainty.
    ///
    /// # Errors
    ///
    /// Returns [`MapCoordinateError`] for a non-finite or negative value.
    pub fn new(value: f64) -> Result<Self, MapCoordinateError> {
        Self::nonnegative(value, MapCoordinateError::NegativeUncertainty)
    }
}

/// How far a decoded asset is known to run.
///
/// An asset with an unknown length differs from an empty asset. The unknown
/// end is named instead of using a bogus frame count.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum AssetExtent {
    /// The decoded asset ends before this exclusive frame bound.
    Bounded(u64),
    /// Nothing has established where the decoded asset ends.
    Unknown,
}

/// The stable coordinate axis of an analysed asset.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct AssetAxis {
    /// Returns how far the decoded asset is known to run.
    #[field(get, copy)]
    extent: AssetExtent,
    /// Returns the sample rate defining asset frames.
    #[field(get, copy)]
    sample_rate: NonZeroU32,
}

impl AssetAxis {
    /// Creates an asset-native coordinate axis.
    ///
    /// An [`AssetExtent::Unknown`] extent leaves positions past the analysed
    /// geometry uncovered rather than outside the domain: an end nobody has
    /// established is no end of file.
    #[must_use]
    pub const fn new(sample_rate: NonZeroU32, extent: AssetExtent) -> Self {
        Self {
            extent,
            sample_rate,
        }
    }

    pub(crate) fn contains(self, frame: AssetFrame) -> bool {
        let AssetExtent::Bounded(frame_count) = self.extent else {
            return true;
        };
        frame
            .0
            .floor()
            .to_u64()
            .is_some_and(|whole_frame| whole_frame < frame_count)
    }

    pub(crate) fn contains_or_eof(self, frame: AssetFrame) -> bool {
        if self.contains(frame) {
            return true;
        }
        let AssetExtent::Bounded(frame_count) = self.extent else {
            return true;
        };
        let frame = f64::from(frame);
        frame.fract() == 0.0 && frame.to_u64() == Some(frame_count)
    }
}

/// The signed live coordinate axis of a session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct SessionAxis {
    /// Returns the output sample rate defining session frames.
    #[field(get, copy)]
    sample_rate: NonZeroU32,
    /// Returns the generation of the signed session-frame axis.
    #[field(get, copy)]
    epoch: SessionEpoch,
}

impl SessionAxis {
    /// Creates a signed live session coordinate axis.
    #[must_use]
    pub const fn new(sample_rate: NonZeroU32, epoch: SessionEpoch) -> Self {
        Self { sample_rate, epoch }
    }
}

/// The coordinate axis carried by one grid snapshot.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum MapAxis {
    /// A bounded decoded-asset axis.
    Asset(AssetAxis),
    /// A signed live session axis.
    Session(SessionAxis),
}

impl MapAxis {
    pub(crate) const fn kind(self) -> AxisKind {
        match self {
            Self::Asset(_) => AxisKind::Asset,
            Self::Session(_) => AxisKind::Session,
        }
    }

    /// Returns the sample rate defining this grid-native frame axis.
    #[must_use]
    pub const fn sample_rate(self) -> NonZeroU32 {
        match self {
            Self::Asset(axis) => axis.sample_rate,
            Self::Session(axis) => axis.sample_rate,
        }
    }
}

/// A position tagged with its grid-native coordinate axis.
#[derive(Clone, Copy, Debug, PartialEq, derive_more::From)]
#[non_exhaustive]
pub enum MapPosition {
    /// A position in decoded asset-native frames.
    #[from]
    Asset(AssetFrame),
    /// A position in signed session frames.
    #[from]
    Session(SessionFrame),
}

impl MapPosition {
    pub(crate) const fn kind(self) -> AxisKind {
        match self {
            Self::Asset(_) => AxisKind::Asset,
            Self::Session(_) => AxisKind::Session,
        }
    }

    pub(crate) fn on_axis(kind: AxisKind, value: f64) -> Option<Self> {
        match kind {
            AxisKind::Asset => AssetFrame::new(value).ok().map(Self::Asset),
            AxisKind::Session => value
                .round()
                .to_i64()
                .map(SessionFrame::new)
                .map(Self::Session),
        }
    }
}

impl TryFrom<MapPosition> for f64 {
    type Error = MapCoordinateError;

    fn try_from(position: MapPosition) -> Result<Self, Self::Error> {
        match position {
            MapPosition::Asset(frame) => Ok(Self::from(frame)),
            MapPosition::Session(frame) => {
                let integer = i64::from(frame);
                let scalar = integer
                    .to_f64()
                    .ok_or(MapCoordinateError::InexactSessionFrame)?;
                if scalar.to_i64() == Some(integer) {
                    Ok(scalar)
                } else {
                    Err(MapCoordinateError::InexactSessionFrame)
                }
            }
        }
    }
}

impl PartialOrd for MapPosition {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match (*self, *other) {
            (Self::Asset(left), Self::Asset(right)) => left.partial_cmp(&right),
            (Self::Session(left), Self::Session(right)) => left.partial_cmp(&right),
            _ => None,
        }
    }
}

/// A coordinate value tied to one exact grid identity and revision.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct MapPoint<T> {
    /// Returns the grid identity and revision carried by this point.
    #[field(get, copy)]
    stamp: BeatGridStamp,
    /// Returns the stamped value.
    #[field(get)]
    value: T,
}

impl<T> MapPoint<T> {
    /// Stamps `value` for use with one immutable grid snapshot.
    #[must_use]
    pub const fn new(stamp: BeatGridStamp, value: T) -> Self {
        Self { stamp, value }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AxisKind {
    Asset,
    Session,
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{AssetFrame, Beat, FrameUncertainty, MapCoordinateError};

    #[kithara::test]
    fn frame_quantities_preserve_domains_without_marker_bounds() {
        fn assert_traits<Value: Clone + Copy + std::fmt::Debug + Default + PartialOrd>() {}

        assert_traits::<AssetFrame>();
        assert_traits::<FrameUncertainty>();
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                FrameUncertainty::new(value),
                Err(MapCoordinateError::NonFinite)
            );
        }
        assert_eq!(
            FrameUncertainty::new(-1.0),
            Err(MapCoordinateError::NegativeUncertainty)
        );
        assert_eq!(f64::from(FrameUncertainty::default()), 0.0);
        assert_eq!(
            f64::from(FrameUncertainty::new(3.5).expect("uncertainty")),
            3.5
        );
        assert_eq!(size_of::<FrameUncertainty>(), size_of::<f64>());
        assert_eq!(size_of::<AssetFrame>(), size_of::<f64>());
    }

    #[kithara::test]
    fn musical_coordinates_preserve_the_validated_domain() {
        assert_eq!(Beat::new(f64::NAN), Err(MapCoordinateError::NonFinite));
        assert_eq!(Beat::new(f64::INFINITY), Err(MapCoordinateError::NonFinite));
        assert_eq!(
            AssetFrame::new(f64::NAN),
            Err(MapCoordinateError::NonFinite)
        );
        assert_eq!(
            AssetFrame::new(f64::NEG_INFINITY),
            Err(MapCoordinateError::NonFinite)
        );
        assert_eq!(
            AssetFrame::new(-1.0),
            Err(MapCoordinateError::NegativeAssetFrame)
        );
        assert_eq!(
            f64::from(
                Beat::new(-1.0)
                    .expect("invariant: negative beats are part of the coordinate domain")
            ),
            -1.0
        );
    }
}

/// A beat on a source grid aligned with a beat on a target grid.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct BeatAlignment {
    /// Returns the point on the grid being aligned.
    #[field(get, copy)]
    source: MapPoint<Beat>,
    /// Returns the corresponding point on the target grid.
    #[field(get, copy)]
    target: MapPoint<Beat>,
}

impl BeatAlignment {
    /// Creates one directionally explicit alignment edge.
    #[must_use]
    pub const fn new(source: MapPoint<Beat>, target: MapPoint<Beat>) -> Self {
        Self { source, target }
    }
}
