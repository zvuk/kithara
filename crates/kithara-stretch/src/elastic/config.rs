use std::{num::NonZeroUsize, ops::RangeInclusive};

use bon::bon;
use kithara_bufpool::PoolRegion;
use kithara_config::Config;
use kithara_derive::Patch;
use num_traits::ToPrimitive;

use super::{ElasticError, ElasticRateEnvelope};
use crate::{BackendCapabilities, StretchKind, consts};

/// Signalsmith preparation geometry.
///
/// [`SignalsmithConfigPatch`] is what a configuration document can say about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Patch, Config)]
#[config(validate_builder, builder(state_mod(vis = "pub")), patch(validate = Self::validate, error = ElasticError), fields(value, get(copy)))]
#[non_exhaustive]
pub struct SignalsmithConfig {
    /// Custom analysis block size in source frames; absent selects the native preset.
    block_frames: Option<NonZeroUsize>,
    /// Custom analysis interval in source frames; absent selects the native preset.
    interval_frames: Option<NonZeroUsize>,
}

impl SignalsmithConfig {
    fn validate(self) -> Result<Self, ElasticError> {
        match (self.block_frames, self.interval_frames) {
            (Some(block), Some(interval)) if interval > block => Err(
                ElasticError::EnginePreparation("Signalsmith interval exceeds its analysis block"),
            ),
            (Some(_), None) | (None, Some(_)) => Err(ElasticError::EnginePreparation(
                "Signalsmith block and interval must be configured together",
            )),
            _ => Ok(self),
        }
    }
}

/// Bungee native synthesis geometry.
///
/// [`BungeeConfigPatch`] is what a configuration document can say about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Patch, Config)]
#[config(default, builder(state_mod(vis = "pub")))]
#[non_exhaustive]
pub struct BungeeConfig {
    /// Base-two synthesis-hop adjustment passed to the native stretcher.
    #[config(value, builder(default), get(copy))]
    log2_synthesis_hop_adjust: i32,
}

/// Per-backend preparation parameters carried by the common elastic facade.
///
/// [`ElasticBackendConfigPatch`] is what a configuration document can say
/// about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Patch, Config)]
#[config(
    builder(state_mod(vis = "pub")),
    patch(fallible),
    fields(nested, get(ref), builder(default))
)]
#[non_exhaustive]
pub struct ElasticBackendConfig {
    #[config(patch(nested))]
    bungee: BungeeConfig,
    #[config(patch(nested, fallible))]
    signalsmith: SignalsmithConfig,
}

/// Numeric continuity policy for exact-span planning.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(validate_builder, patch(validate = Self::validate, error = ElasticError), fields(value, get(copy)))]
#[non_exhaustive]
pub struct ElasticSpanConfig {
    /// Source-frame tolerance for adjacent spans; defaults to `1e-6`.
    #[config(builder(default = consts::CONTINUITY_TOLERANCE))]
    continuity_tolerance: f64,
    /// Per-block source-frame correction limit; defaults to one frame.
    #[config(builder(default = consts::MAX_CORRECTION_PER_BLOCK))]
    max_correction_per_block: f64,
    /// Accepted boundary phase error; defaults to one source frame.
    #[config(builder(default = consts::MAX_PHASE_ERROR))]
    max_phase_error: f64,
}

impl ElasticSpanConfig {
    fn validate(self) -> Result<Self, ElasticError> {
        if let Some((field, value)) = [
            ("continuity_tolerance", self.continuity_tolerance),
            ("max_phase_error", self.max_phase_error),
            ("max_correction_per_block", self.max_correction_per_block),
        ]
        .into_iter()
        .find(|(_, value)| !value.is_finite() || *value <= 0.0)
        {
            return Err(ElasticError::InvalidSpanConfig { field, value });
        }
        Ok(self)
    }
}

/// Engine preparation resources and fixed frame limits.
#[derive(Clone, Debug, Config, fieldwork::Fieldwork)]
#[config(builder(existing))]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct ElasticConfig<S> {
    #[config(nested)]
    #[cfg_attr(
        any(feature = "stretch-signalsmith", feature = "stretch-bungee"),
        field(get(copy), vis = "pub(crate)")
    )]
    backends: ElasticBackendConfig,
    #[config(skip = "effective prepared geometry")]
    #[field(get(copy), vis = "pub(crate)")]
    shape: ElasticShape,
    /// Shared pool region used by engines that need planar scratch.
    #[config(skip = "injected shared pool region", get(ref))]
    pools: PoolRegion<S>,
    /// Selected compiled implementation.
    #[config(value, get(copy))]
    backend: StretchKind,
}

#[bon]
impl<S> ElasticConfig<S> {
    /// Builds a validated preparation config with its shared pool region.
    ///
    /// # Errors
    /// Returns [`ElasticError`] when a scalar is zero, the requested rate
    /// policy has no representable request, or a value cannot be represented
    /// by the native engines.
    #[builder(
        builder_type(vis = "pub"),
        start_fn(name = builder, vis = "pub"),
        finish_fn(vis = "pub")
    )]
    fn new(
        #[builder(default)] backend: StretchKind,
        #[builder(default)] backends: ElasticBackendConfig,
        pools: PoolRegion<S>,
        sample_rate: u32,
        channels: usize,
        max_source_frames: usize,
        max_output_frames: usize,
        #[builder(
            default = consts::MIN_SOURCE_FRAMES_PER_OUTPUT
                ..=consts::MAX_SOURCE_FRAMES_PER_OUTPUT
        )]
        rate_envelope: RangeInclusive<f64>,
    ) -> Result<Self, ElasticError> {
        if sample_rate == 0 {
            return Err(ElasticError::InvalidSampleRate);
        }
        let channels = channel_count(channels)?;
        let max_source_frames = frame_count(
            max_source_frames,
            ElasticError::InvalidSourceFrameLimit,
            ElasticError::SourceFrameLimitOutOfRange,
        )?;
        let max_output_frames = frame_count(
            max_output_frames,
            ElasticError::InvalidOutputFrameLimit,
            ElasticError::OutputFrameLimitOutOfRange,
        )?;
        let shape = ElasticShape::new(
            channels,
            max_output_frames,
            max_source_frames,
            sample_rate,
            ElasticRateEnvelope::try_from(rate_envelope)?,
            backend.capabilities(),
        )?;
        Ok(Self {
            backends,
            shape,
            pools,
            backend,
        })
    }

    delegate::delegate! {
        to self.shape {
            /// Prepared interleaved channel count.
            #[must_use]
            pub fn channels(&self) -> usize;
            /// Largest accepted output block in frames.
            #[must_use]
            pub fn max_output_frames(&self) -> usize;
            /// Largest accepted source block in frames.
            #[must_use]
            pub fn max_source_frames(&self) -> usize;
            /// Prepared source sample rate in Hz.
            #[must_use]
            pub fn sample_rate(&self) -> u32;
            /// Effective source-frame advance range after preparation.
            #[must_use]
            pub fn rate_envelope(&self) -> ElasticRateEnvelope;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy, vis = "pub(crate)")]
pub(crate) struct ElasticShape {
    #[field(get(copy))]
    rate_envelope: ElasticRateEnvelope,
    sample_rate: u32,
    channels: usize,
    max_output_frames: usize,
    max_source_frames: usize,
}

impl ElasticShape {
    fn new(
        channels: usize,
        max_output_frames: usize,
        max_source_frames: usize,
        sample_rate: u32,
        configured_rate_envelope: ElasticRateEnvelope,
        functions: BackendCapabilities,
    ) -> Result<Self, ElasticError> {
        let max_output_frames_f64 = max_output_frames
            .to_f64()
            .ok_or(ElasticError::OutputFrameLimitOutOfRange(max_output_frames))?;
        let max_source_frames_f64 = max_source_frames
            .to_f64()
            .ok_or(ElasticError::SourceFrameLimitOutOfRange(max_source_frames))?;
        let (backend_min_rate, backend_max_rate) = if functions.contains(BackendCapabilities::RATE)
        {
            (
                consts::MIN_SOURCE_FRAMES_PER_OUTPUT,
                consts::MAX_SOURCE_FRAMES_PER_OUTPUT,
            )
        } else {
            (1.0, 1.0)
        };
        let min_rate = configured_rate_envelope
            .min_source_frames_per_output()
            .max(backend_min_rate)
            .max(1.0 / max_output_frames_f64);
        let max_rate = configured_rate_envelope
            .max_source_frames_per_output()
            .min(backend_max_rate)
            .min(max_source_frames_f64);
        let rate_envelope = ElasticRateEnvelope::try_from(min_rate..=max_rate)?;
        if !rate_envelope.has_representable_request(max_source_frames, max_output_frames) {
            return Err(ElasticError::InvalidRateEnvelope {
                max: max_rate,
                min: min_rate,
            });
        }

        Ok(Self {
            rate_envelope,
            sample_rate,
            channels,
            max_output_frames,
            max_source_frames,
        })
    }
}

/// [`kithara_signal::AudioSpec`] represents channel counts with `u16`.
fn channel_count(value: usize) -> Result<usize, ElasticError> {
    if value == 0 {
        return Err(ElasticError::InvalidChannelCount);
    }
    u16::try_from(value).map_err(|_| ElasticError::ChannelCountOutOfRange(value))?;
    Ok(value)
}

/// Backends address frame blocks with `i32`, so every prepared count is
/// positive and representable there.
fn frame_count(
    value: usize,
    empty: ElasticError,
    out_of_range: fn(usize) -> ElasticError,
) -> Result<usize, ElasticError> {
    if value == 0 {
        return Err(empty);
    }
    i32::try_from(value).map_err(|_| out_of_range(value))?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::pools;

    #[kithara::test]
    fn span_config_requires_finite_positive_values() {
        for (continuity_tolerance, max_phase_error, max_correction_per_block) in [
            (0.0, 1.0, 1.0),
            (1.0e-6, f64::NAN, 1.0),
            (1.0e-6, 1.0, f64::INFINITY),
        ] {
            let result = ElasticSpanConfig::builder()
                .continuity_tolerance(continuity_tolerance)
                .max_phase_error(max_phase_error)
                .max_correction_per_block(max_correction_per_block)
                .build();
            assert!(matches!(
                result,
                Err(ElasticError::InvalidSpanConfig { .. })
            ));
        }
    }

    #[kithara::test]
    fn span_config_uses_runtime_policy_defaults() {
        let config = ElasticSpanConfig::builder()
            .build()
            .expect("invariant: defaults form a valid span policy");

        assert_eq!(config.continuity_tolerance(), 1.0e-6);
        assert_eq!(config.max_phase_error(), 1.0);
        assert_eq!(config.max_correction_per_block(), 1.0);
    }

    #[kithara::test]
    fn span_config_preserves_valid_policy_values() {
        let config = ElasticSpanConfig::builder()
            .continuity_tolerance(1.0e-5)
            .max_phase_error(0.5)
            .max_correction_per_block(0.25)
            .build()
            .expect("invariant: finite positive span policy");

        assert_eq!(config.continuity_tolerance(), 1.0e-5);
        assert_eq!(config.max_phase_error(), 0.5);
        assert_eq!(config.max_correction_per_block(), 0.25);
        let values = config.values();
        assert_eq!(values.continuity_tolerance, 1.0e-5);
        assert_eq!(values.max_phase_error, 0.5);
        assert_eq!(values.max_correction_per_block, 0.25);
    }

    #[kithara::test]
    fn config_names_the_shape_field_it_rejects() {
        let out_of_range = usize::try_from(i32::MAX).map_or(usize::MAX, |limit| limit + 1);

        for ((sample_rate, channels, max_source_frames, max_output_frames), expected) in [
            ((0, 2, 512, 512), ElasticError::InvalidSampleRate),
            ((48_000, 0, 512, 512), ElasticError::InvalidChannelCount),
            (
                (48_000, out_of_range, 512, 512),
                ElasticError::ChannelCountOutOfRange(out_of_range),
            ),
            ((48_000, 2, 0, 512), ElasticError::InvalidSourceFrameLimit),
            (
                (48_000, 2, out_of_range, 512),
                ElasticError::SourceFrameLimitOutOfRange(out_of_range),
            ),
            ((48_000, 2, 512, 0), ElasticError::InvalidOutputFrameLimit),
            (
                (48_000, 2, 512, out_of_range),
                ElasticError::OutputFrameLimitOutOfRange(out_of_range),
            ),
        ] {
            let actual = ElasticConfig::builder()
                .pools(pools())
                .sample_rate(sample_rate)
                .channels(channels)
                .max_source_frames(max_source_frames)
                .max_output_frames(max_output_frames)
                .build();

            assert!(matches!(actual, Err(error) if error == expected));
        }
    }

    #[kithara::test]
    fn config_defaults_to_the_backend_rate_envelope() {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(960)
            .max_output_frames(480)
            .build()
            .expect("valid elastic config");
        let envelope = config.rate_envelope();

        assert_eq!(config.backend(), StretchKind::default());
        let supports_rate = config
            .backend()
            .capabilities()
            .contains(BackendCapabilities::RATE);
        assert_eq!(
            envelope.min_source_frames_per_output(),
            if supports_rate { 0.05 } else { 1.0 }
        );
        assert_eq!(
            envelope.max_source_frames_per_output(),
            if supports_rate { 4.0 } else { 1.0 }
        );
    }

    #[kithara::test]
    fn backend_geometry_has_one_configured_default_owner() {
        let backends = ElasticBackendConfig::builder().build();

        assert_eq!(backends.signalsmith().block_frames(), None);
        assert_eq!(backends.signalsmith().interval_frames(), None);
        assert_eq!(backends.bungee().log2_synthesis_hop_adjust(), 0);
    }

    #[kithara::test]
    fn elastic_config_carries_backend_geometry() {
        let signalsmith = SignalsmithConfig::builder()
            .block_frames(NonZeroUsize::new(512).expect("fixture block is non-zero"))
            .interval_frames(NonZeroUsize::new(16).expect("fixture interval is non-zero"))
            .build()
            .expect("valid Signalsmith geometry");
        let bungee = BungeeConfig::builder()
            .log2_synthesis_hop_adjust(-2)
            .build();
        let backends = ElasticBackendConfig::builder()
            .signalsmith(signalsmith)
            .bungee(bungee)
            .build();
        let config = ElasticConfig::builder()
            .backends(backends)
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(960)
            .max_output_frames(480)
            .build()
            .expect("fixture backend geometry is valid");

        assert_eq!(config.backends, backends);
        assert_eq!(
            config.values().backends.signalsmith.block_frames,
            backends.signalsmith().block_frames()
        );
    }

    #[kithara::test]
    fn signalsmith_builder_rejects_an_interval_larger_than_its_block() {
        let result = SignalsmithConfig::builder()
            .block_frames(NonZeroUsize::new(16).expect("fixture block is non-zero"))
            .interval_frames(NonZeroUsize::new(32).expect("fixture interval is non-zero"))
            .build();

        assert!(matches!(
            result,
            Err(ElasticError::EnginePreparation(
                "Signalsmith interval exceeds its analysis block"
            ))
        ));
    }

    #[kithara::test]
    #[case::block_only(true)]
    #[case::interval_only(false)]
    fn signalsmith_builder_requires_both_custom_values(#[case] block_only: bool) {
        let frames = NonZeroUsize::new(32).expect("fixture geometry is non-zero");
        let result = if block_only {
            SignalsmithConfig::builder().block_frames(frames).build()
        } else {
            SignalsmithConfig::builder().interval_frames(frames).build()
        };

        assert!(matches!(
            result,
            Err(ElasticError::EnginePreparation(
                "Signalsmith block and interval must be configured together"
            ))
        ));
    }

    #[kithara::test]
    fn config_intersects_the_rate_policy_with_common_and_prepared_limits() {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(2)
            .max_output_frames(40)
            .rate_envelope(0.01..=8.0)
            .build()
            .expect("valid elastic config");
        let envelope = config.rate_envelope();

        let supports_rate = config
            .backend()
            .capabilities()
            .contains(BackendCapabilities::RATE);
        assert_eq!(
            envelope.min_source_frames_per_output(),
            if supports_rate { 0.05 } else { 1.0 }
        );
        assert_eq!(
            envelope.max_source_frames_per_output(),
            if supports_rate { 2.0 } else { 1.0 }
        );
    }

    #[kithara::test]
    fn config_rejects_a_rate_envelope_without_a_representable_request() {
        let result = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(4)
            .max_output_frames(4)
            .rate_envelope(5.0..=6.0)
            .build();

        let max = if StretchKind::default()
            .capabilities()
            .contains(BackendCapabilities::RATE)
        {
            4.0
        } else {
            1.0
        };
        assert_eq!(
            result.err(),
            Some(ElasticError::InvalidRateEnvelope { min: 5.0, max })
        );
    }

    #[kithara::test]
    fn config_rejects_a_continuous_window_without_a_discrete_request() {
        let result = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(1)
            .max_output_frames(100)
            .rate_envelope(0.051..=0.052)
            .build();

        let min = if StretchKind::default()
            .capabilities()
            .contains(BackendCapabilities::RATE)
        {
            0.051
        } else {
            1.0
        };
        assert_eq!(
            result.err(),
            Some(ElasticError::InvalidRateEnvelope { min, max: 0.052 })
        );
    }

    #[cfg(any(
        feature = "stretch-signalsmith",
        feature = "stretch-bungee",
        feature = "stretch-glide"
    ))]
    #[kithara::test]
    fn config_preserves_a_continuous_window_with_a_discrete_request() {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(2)
            .max_output_frames(100)
            .rate_envelope(0.051..=0.052)
            .build()
            .expect("2/39 is representable inside the configured window");

        assert_eq!(
            config.rate_envelope(),
            ElasticRateEnvelope::try_from(0.051..=0.052)
                .expect("invariant: finite positive ordered envelope")
        );
    }

    #[cfg(any(
        feature = "stretch-signalsmith",
        feature = "stretch-bungee",
        feature = "stretch-glide"
    ))]
    #[kithara::test]
    fn config_accepts_a_request_on_the_tolerated_ulp_boundary() {
        let boundary = 0.75_f64.next_up();
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(3)
            .max_output_frames(4)
            .rate_envelope(boundary..=boundary)
            .build()
            .expect("3/4 is one rounding step below the declared boundary");

        assert!(config.rate_envelope().contains_rate(0.75));
    }

    #[cfg(any(
        feature = "stretch-signalsmith",
        feature = "stretch-bungee",
        feature = "stretch-glide"
    ))]
    #[kithara::test]
    fn config_accounts_for_rounding_the_request_rate() {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(2)
            .max_output_frames(3)
            .rate_envelope(0.625_000_000_000_000_1..=0.666_666_666_666_666_5)
            .build()
            .expect("2/3 rounds to the accepted upper boundary");

        assert!(config.rate_envelope().contains_rate(2.0 / 3.0));
    }

    #[cfg(feature = "stretch-identity")]
    #[kithara::test]
    #[case::broad(0.05..=4.0)]
    #[case::unity(1.0..=1.0)]
    fn identity_intersects_policy_with_unity(#[case] rate_envelope: RangeInclusive<f64>) {
        let config = ElasticConfig::builder()
            .backend(StretchKind::Identity)
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(7)
            .max_output_frames(4)
            .rate_envelope(rate_envelope)
            .build()
            .expect("the policy contains unity");

        assert_eq!(config.max_source_frames(), 7);
        assert_eq!(config.max_output_frames(), 4);
        assert_eq!(config.rate_envelope().min_source_frames_per_output(), 1.0);
        assert_eq!(config.rate_envelope().max_source_frames_per_output(), 1.0);
    }

    #[cfg(feature = "stretch-identity")]
    #[kithara::test]
    #[case::below(0.05..=0.5, 1.0, 0.5)]
    #[case::above(2.0..=4.0, 2.0, 1.0)]
    fn identity_rejects_policy_excluding_unity(
        #[case] rate_envelope: RangeInclusive<f64>,
        #[case] min: f64,
        #[case] max: f64,
    ) {
        let result = ElasticConfig::builder()
            .backend(StretchKind::Identity)
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(4)
            .max_output_frames(4)
            .rate_envelope(rate_envelope)
            .build();

        assert_eq!(
            result.err(),
            Some(ElasticError::InvalidRateEnvelope { min, max })
        );
    }
}
