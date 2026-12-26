use std::num::NonZeroU16;

use kithara::{
    abr::AbrMode,
    play::{CrossfadeCurve, CrossfadeLength, CrossfadeSettings, PlayError, TimeRange},
    queue::{ActionAtItemEnd, PlaybackOrder, QueueError, RepeatMode, TrackStatus, Transition},
};

use super::{
    FfiAbrMode, FfiActionAtItemEnd, FfiCrossfadeCurve, FfiCrossfadeLength, FfiCrossfadeSettings,
    FfiError, FfiPlaybackOrder, FfiRepeatMode, FfiTimeRange, FfiTrackStatus, FfiTransition,
    duration_to_seconds,
};

macro_rules! ffi_from_unknown {
    ($src:ty => $dst:ty { $($from:ident => $to:ident),+ $(,)? }) => {
        impl From<$src> for $dst {
            fn from(value: $src) -> Self {
                match value {
                    $(<$src>::$from => Self::$to,)+
                    _ => Self::Unknown,
                }
            }
        }
    };
}

macro_rules! ffi_try_from {
    ($src:ty => $dst:ty, $err:ty = $unknown:expr; { $($from:ident => $to:ident),+ $(,)? }) => {
        impl TryFrom<$src> for $dst {
            type Error = $err;

            fn try_from(value: $src) -> Result<Self, Self::Error> {
                match value {
                    $(<$src>::$from => Ok(Self::$to),)+
                    <$src>::Unknown => Err($unknown),
                }
            }
        }
    };
}

impl From<PlayError> for FfiError {
    fn from(err: PlayError) -> Self {
        match err {
            PlayError::NotReady | PlayError::NoActiveSlot => Self::NotReady,
            PlayError::ItemFailed(failure) => Self::ItemFailed {
                failure: failure.into(),
            },
            PlayError::SeekFailed { position } => Self::SeekFailed {
                reason: format!("position {position:?}"),
            },
            PlayError::EngineNotRunning => Self::EngineNotRunning,
            err @ (PlayError::ItemConsumed { .. }
            | PlayError::ArmedItemMismatch { .. }
            | PlayError::FxSlot(_)
            | PlayError::EqBandOutOfRange { .. }
            | PlayError::InvalidParameter { .. }) => Self::InvalidArgument {
                reason: err.to_string(),
            },
            err => Self::Internal {
                description: err.to_string(),
            },
        }
    }
}

impl From<TrackStatus> for FfiTrackStatus {
    fn from(value: TrackStatus) -> Self {
        match value {
            TrackStatus::Pending => Self::Pending,
            TrackStatus::Loading => Self::Loading,
            TrackStatus::Slow => Self::Slow,
            TrackStatus::Loaded => Self::Loaded,
            TrackStatus::Failed(failure) => Self::Failed {
                failure: failure.into(),
            },
            TrackStatus::Consumed => Self::Consumed,
            TrackStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<QueueError> for FfiError {
    fn from(err: QueueError) -> Self {
        match err {
            QueueError::Play(err) => err.into(),
            QueueError::NotReady(_) => Self::NotReady,
            err => Self::Internal {
                description: err.to_string(),
            },
        }
    }
}

#[cfg(all(feature = "uniffi", not(target_arch = "wasm32")))]
impl From<uniffi::UnexpectedUniFFICallbackError> for FfiError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Internal {
            description: e.reason,
        }
    }
}

impl From<CrossfadeLength> for FfiCrossfadeLength {
    fn from(value: CrossfadeLength) -> Self {
        match value {
            CrossfadeLength::Seconds(secs) => Self::Seconds(secs),
            CrossfadeLength::Bars(bars) => Self::Bars(bars.get()),
        }
    }
}

impl TryFrom<FfiCrossfadeLength> for CrossfadeLength {
    type Error = FfiError;

    fn try_from(value: FfiCrossfadeLength) -> Result<Self, Self::Error> {
        Ok(match value {
            FfiCrossfadeLength::Seconds(secs) => Self::Seconds(secs),
            FfiCrossfadeLength::Bars(bars) => {
                let bars = NonZeroU16::new(bars).ok_or_else(|| FfiError::InvalidArgument {
                    reason: "crossfade bars must be positive".into(),
                })?;
                Self::Bars(bars)
            }
        })
    }
}

impl From<CrossfadeSettings> for FfiCrossfadeSettings {
    fn from(value: CrossfadeSettings) -> Self {
        Self {
            duration: value.duration.into(),
            curve: match value.curve {
                CrossfadeCurve::Linear => FfiCrossfadeCurve::Linear,
                CrossfadeCurve::EqualPower => FfiCrossfadeCurve::EqualPower,
                _ => FfiCrossfadeCurve::Unknown,
            },
            depth: value.depth,
            position: value.position,
        }
    }
}

impl TryFrom<FfiCrossfadeSettings> for CrossfadeSettings {
    type Error = FfiError;

    fn try_from(value: FfiCrossfadeSettings) -> Result<Self, Self::Error> {
        let curve = match value.curve {
            FfiCrossfadeCurve::Linear => CrossfadeCurve::Linear,
            FfiCrossfadeCurve::EqualPower => CrossfadeCurve::EqualPower,
            FfiCrossfadeCurve::Unknown => {
                return Err(FfiError::InvalidArgument {
                    reason: "unknown crossfade curve".into(),
                });
            }
        };
        let duration = CrossfadeLength::try_from(value.duration)?;
        Self::new(duration, curve, value.depth, value.position)
            .map_err(|error| FfiError::from(PlayError::from(error)))
    }
}

ffi_try_from!(FfiPlaybackOrder => PlaybackOrder, FfiError = FfiError::InvalidArgument {
    reason: "unknown playback order".into(),
}; {
    Sequential => Sequential,
    Shuffle => Shuffle,
});

ffi_from_unknown!(PlaybackOrder => FfiPlaybackOrder {
    Sequential => Sequential,
    Shuffle => Shuffle,
});

ffi_try_from!(FfiActionAtItemEnd => ActionAtItemEnd, FfiError = FfiError::InvalidArgument {
    reason: "unknown terminal action".into(),
}; {
    Advance => Advance,
    Pause => Pause,
    None => None,
});

ffi_from_unknown!(ActionAtItemEnd => FfiActionAtItemEnd {
    Advance => Advance,
    Pause => Pause,
    None => None,
});

ffi_from_unknown!(RepeatMode => FfiRepeatMode {
    Off => Off,
    One => One,
    All => All,
});

ffi_try_from!(FfiRepeatMode => RepeatMode, FfiRepeatMode = FfiRepeatMode::Unknown; {
    Off => Off,
    One => One,
    All => All,
});

impl From<TimeRange> for FfiTimeRange {
    fn from(tr: TimeRange) -> Self {
        Self {
            start_seconds: duration_to_seconds(tr.start),
            duration_seconds: duration_to_seconds(tr.duration),
        }
    }
}

impl TryFrom<FfiTransition> for Transition {
    type Error = FfiError;

    fn try_from(t: FfiTransition) -> Result<Self, Self::Error> {
        Ok(match t {
            FfiTransition::Cut => Self::None,
            FfiTransition::Crossfade => Self::Crossfade,
            FfiTransition::CrossfadeWith { settings } => Self::CrossfadeWith {
                settings: settings.try_into()?,
            },
        })
    }
}

impl From<FfiAbrMode> for AbrMode {
    fn from(mode: FfiAbrMode) -> Self {
        match mode {
            FfiAbrMode::Auto => Self::Auto(None),
            FfiAbrMode::Manual { variant_index } => Self::manual(variant_index as usize),
        }
    }
}

/// ABR bandwidth cap, in bits/sec, from the caller's Wi-Fi and cellular
/// ceilings: the tighter of the non-zero ones. `None` when both are unset
/// (`0.0`), letting ABR consider every variant. Saturates at [`u64::MAX`]:
/// FFI callers pass any `f64`.
pub(crate) fn peak_bitrate_cap(wifi_bps: f64, cellular_bps: f64) -> Option<u64> {
    let cap = [wifi_bps, cellular_bps]
        .into_iter()
        .filter(|v| *v > 0.0)
        .reduce(f64::min)
        .filter(|v| v.is_finite())?;
    Some(num_traits::cast(cap.trunc()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::peak_bitrate_cap;

    #[kithara::test]
    fn peak_bitrate_cap_picks_the_tighter_non_zero_ceiling() {
        assert_eq!(peak_bitrate_cap(2_000_000.0, 500_000.0), Some(500_000));
        assert_eq!(peak_bitrate_cap(0.0, 750_000.0), Some(750_000));
        assert_eq!(peak_bitrate_cap(0.0, 0.0), None);
        assert_eq!(peak_bitrate_cap(f64::INFINITY, 0.0), None);
        assert_eq!(peak_bitrate_cap(1e30, 0.0), Some(u64::MAX));
    }
}
