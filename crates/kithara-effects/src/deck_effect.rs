use std::{fmt, num::NonZeroU32, ops::RangeInclusive};

use kithara_dsp::{StatefulSample, filter::StatefulError};

/// Interpolation in an effect parameter's native unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxParamMapping {
    Linear,
    Log,
}

/// The native unit a deck effect parameter exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FxParamUnit {
    /// A multiplicative ratio relative to unity.
    Ratio,
    /// Duration in seconds.
    Seconds,
    Frames,
    Hertz,
    /// Level in decibels relative to unity.
    Decibels,
}

/// An immutable native parameter domain; no mapping means integral steps.
#[derive(Clone, Debug, PartialEq)]
pub struct FxParamDescriptor {
    range: RangeInclusive<f64>,
    unit: FxParamUnit,
    mapping: Option<FxParamMapping>,
}

impl FxParamDescriptor {
    /// Checks finite ordered bounds, positive log bounds and integral stepped bounds.
    #[must_use]
    pub fn checked(
        range: RangeInclusive<f64>,
        unit: FxParamUnit,
        mapping: Option<FxParamMapping>,
    ) -> Option<Self> {
        let (min, max) = (*range.start(), *range.end());
        if !min.is_finite()
            || !max.is_finite()
            || min > max
            || match mapping {
                Some(FxParamMapping::Linear) => false,
                Some(FxParamMapping::Log) => min <= 0.0,
                None => min.fract() != 0.0 || max.fract() != 0.0,
            }
        {
            return None;
        }
        Some(Self {
            range,
            unit,
            mapping,
        })
    }

    /// Whether `value` is finite, in range and integral for a stepped parameter.
    #[must_use]
    pub fn contains(&self, value: f64) -> bool {
        value.is_finite()
            && self.range.contains(&value)
            && (self.mapping.is_some() || value.fract() == 0.0)
    }

    /// Continuous interpolation, or no mapping for integral steps.
    #[must_use]
    pub fn mapping(&self) -> Option<FxParamMapping> {
        self.mapping
    }

    /// The inclusive domain in native units.
    #[must_use]
    pub fn range(&self) -> &RangeInclusive<f64> {
        &self.range
    }

    /// The parameter's native unit.
    #[must_use]
    pub fn unit(&self) -> FxParamUnit {
        self.unit
    }
}

/// One effect parameter's index and native-unit value, checked by render before application.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FxParamChange {
    pub index: usize,
    pub value: f64,
}

/// A graph representation and the sample type of its prepared planes.
pub trait EffectFormat: 'static {
    type Plane: Copy;
}

impl EffectFormat for f32 {
    type Plane = f32;
}

impl<T: StatefulSample> EffectFormat for kithara_signal::Sample<T> {
    type Plane = T::History;
}

/// Prepared FX processor for a deck unit, shared send, or master chain.
/// Master chain processors pass the full signal on.
///
/// It arrives prepared off the audio thread with all the memory it uses when
/// its owner is built, and stays there for the owner's lifetime.
pub trait DeckEffect<W: EffectFormat = f32>: Send {
    /// Domains prepared outside RT. They MUST remain unchanged for the deck's lifetime,
    /// across every supported sample-rate retune; storage MUST cover that domain.
    fn parameters(&self) -> &[FxParamDescriptor];

    /// Processes planar stereo `input` into `wet` of equal length.
    /// Deck units and sends emit wet only; master processors emit the full
    /// signal.
    fn process(&mut self, input: [&[W::Plane]; 2], wet: [&mut [W::Plane]; 2]);

    /// Starts afresh with the present parameter values. No history, glide or
    /// fade remains. Neither allocates nor frees.
    fn reset(&mut self);

    /// Applies a declared change validated against [`DeckEffect::parameters`]
    /// from the next frame processed, without allocating or freeing.
    fn set(&mut self, change: FxParamChange);

    /// Applies the master half-beat duration in seconds from the next frame.
    /// Effects without tempo controls retain their settings.
    fn set_half_beat(&mut self, _seconds: f64) {}

    /// Reports whether silent input stays silent with no pending glide, fade
    /// or tail. Until true, the owner keeps calling on silent input.
    fn tail_exhausted(&self) -> bool;

    /// Retunes all the effect derives from the sample rate to `sample_rate`,
    /// from the next frame processed, without allocating or freeing.
    fn update_sample_rate(&mut self, sample_rate: NonZeroU32);
}

impl<W: EffectFormat> fmt::Debug for dyn DeckEffect<W> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DeckEffect")
    }
}

macro_rules! impl_deck_effect {
    ($ty:ty) => {
        impl $crate::DeckEffect for $ty {
            fn parameters(&self) -> &[$crate::FxParamDescriptor] {
                Self::parameters(self)
            }

            fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
                let [left, right] = wet;
                if Self::process(self, input, [&mut *left, &mut *right]).is_err() {
                    left.fill(0.0);
                    right.fill(0.0);
                }
            }

            fn set(&mut self, change: $crate::FxParamChange) {
                let _ = Self::set(self, change);
            }

            fn reset(&mut self) {
                Self::reset(self);
            }

            fn tail_exhausted(&self) -> bool {
                Self::tail_exhausted(self)
            }

            fn update_sample_rate(&mut self, sample_rate: ::std::num::NonZeroU32) {
                let _ = self.retune(sample_rate);
            }
        }
    };
}

pub(crate) use impl_deck_effect;

#[inline]
pub(crate) fn process_stereo_chunks<const CHUNK: usize, E>(
    input: [&[f32]; 2],
    wet: [&mut [f32]; 2],
    shape_err: E,
    mut process_span: impl FnMut([&[f32]; 2], [&mut [f32]; 2]) -> Result<(), E>,
) -> Result<(), E> {
    stereo_frame_count(input, &wet).ok_or(shape_err)?;
    let [first, second] = input;
    let [left, right] = wet;
    for (((in_left, in_right), out_left), out_right) in first
        .chunks(CHUNK)
        .zip(second.chunks(CHUNK))
        .zip(left.chunks_mut(CHUNK))
        .zip(right.chunks_mut(CHUNK))
    {
        process_span([in_left, in_right], [out_left, out_right])?;
    }
    Ok(())
}

pub(crate) fn checked_domains<const N: usize>(
    domains: [(RangeInclusive<f64>, FxParamUnit, FxParamMapping); N],
) -> Option<[FxParamDescriptor; N]> {
    let mut checked = [const { None }; N];
    for (slot, (range, unit, mapping)) in checked.iter_mut().zip(domains) {
        *slot = Some(FxParamDescriptor::checked(range, unit, Some(mapping))?);
    }
    Some(checked.map(|slot| slot.expect("every domain slot populated by the loop above")))
}

#[inline]
pub(crate) fn stereo_frame_count<W>(input: [&[W]; 2], wet: &[&mut [W]; 2]) -> Option<usize> {
    let [first, second] = input;
    let frames = first.len();
    (second.len() == frames && wet.iter().all(|plane| plane.len() == frames)).then_some(frames)
}

pub(crate) fn process_working<T, E, F>(
    effect: &mut E,
    input: [&[T::History]; 2],
    wet: [&mut [T::History]; 2],
    mut step: F,
) where
    T: StatefulSample,
    E: DeckEffect<kithara_signal::Sample<T>>,
    F: FnMut(&mut E, [T::History; 2]) -> Result<[T::History; 2], StatefulError>,
{
    if stereo_frame_count(input, &wet).is_none() {
        for plane in wet {
            plane.fill(T::ZERO);
        }
        return;
    }
    let [left, right] = wet;
    let [a, b] = input;
    for (i, (&a, &b)) in a.iter().zip(b).enumerate() {
        let Ok([l, r]) = step(effect, [a, b]) else {
            effect.reset();
            left.fill(T::ZERO);
            right.fill(T::ZERO);
            return;
        };
        (left[i], right[i]) = (l, r);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    #[case(-1.0, 1.0, Some(FxParamMapping::Linear), true)]
    #[case(0.0, 0.0, Some(FxParamMapping::Linear), true)]
    #[case(1.0, 0.0, Some(FxParamMapping::Linear), false)]
    #[case(f64::NAN, 1.0, Some(FxParamMapping::Linear), false)]
    #[case(0.0, f64::INFINITY, Some(FxParamMapping::Linear), false)]
    #[case(f64::NEG_INFINITY, 0.0, Some(FxParamMapping::Linear), false)]
    #[case(0.0, 1.0, Some(FxParamMapping::Log), false)]
    #[case(0.001, 1.0, Some(FxParamMapping::Log), true)]
    #[case(0.5, 2.0, None, false)]
    #[case(0.0, 2.0, None, true)]
    fn fx_param_descriptor_checks_its_domain(
        #[case] min: f64,
        #[case] max: f64,
        #[case] mapping: Option<FxParamMapping>,
        #[case] valid: bool,
    ) {
        let descriptor = FxParamDescriptor::checked(min..=max, FxParamUnit::Ratio, mapping);
        assert_eq!(descriptor.is_some(), valid);
        if let Some(descriptor) = descriptor {
            assert_eq!(descriptor.range(), &(min..=max));
            assert_eq!(descriptor.mapping(), mapping);
            assert_eq!(descriptor.unit(), FxParamUnit::Ratio);
        }
    }

    #[kithara::test]
    fn fx_param_descriptor_checks_values_and_steps() {
        for mapping in [
            Some(FxParamMapping::Linear),
            Some(FxParamMapping::Log),
            None,
        ] {
            let descriptor =
                FxParamDescriptor::checked(1.0..=3.0, FxParamUnit::Ratio, mapping).unwrap();
            for value in [1.0, 2.0, 3.0] {
                assert!(descriptor.contains(value));
            }
            for value in [0.0, 4.0, f64::NAN, f64::NEG_INFINITY, f64::INFINITY] {
                assert!(!descriptor.contains(value));
            }
            assert_eq!(descriptor.contains(1.5), mapping.is_some());
        }
    }

    #[kithara::test]
    fn process_stereo_chunks_rejects_mismatched_planes() {
        let left_in = [0.0_f32; 4];
        let right_in = [0.0_f32; 3];
        let mut left_out = [0.0_f32; 4];
        let mut right_out = [0.0_f32; 4];
        let result = process_stereo_chunks::<2, &str>(
            [&left_in, &right_in],
            [&mut left_out, &mut right_out],
            "shape",
            |_, _| Ok(()),
        );
        assert_eq!(result, Err("shape"));
    }

    #[kithara::test]
    fn process_stereo_chunks_splits_into_chunk_spans() {
        let left_in = [1.0_f32, 2.0, 3.0, 4.0, 5.0];
        let right_in = [6.0_f32, 7.0, 8.0, 9.0, 10.0];
        let mut left_out = [0.0_f32; 5];
        let mut right_out = [0.0_f32; 5];
        let mut spans = Vec::new();
        process_stereo_chunks::<2, ()>(
            [&left_in, &right_in],
            [&mut left_out, &mut right_out],
            (),
            |input, wet| {
                spans.push((input[0].len(), input[1].len(), wet[0].len(), wet[1].len()));
                wet[0].copy_from_slice(input[0]);
                wet[1].copy_from_slice(input[1]);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(spans, vec![(2, 2, 2, 2), (2, 2, 2, 2), (1, 1, 1, 1)]);
        assert_eq!(left_out, left_in);
        assert_eq!(right_out, right_in);
    }

    #[kithara::test]
    fn stereo_frame_count_accepts_matching_planes() {
        let left_in = [0.0_f32; 8];
        let right_in = [0.0_f32; 8];
        let mut left_out = [0.0_f32; 8];
        let mut right_out = [0.0_f32; 8];
        assert_eq!(
            stereo_frame_count([&left_in, &right_in], &[&mut left_out, &mut right_out]),
            Some(8)
        );
    }

    #[kithara::test]
    fn stereo_frame_count_rejects_mismatched_planes() {
        let left_in = [0.0_f32; 4];
        let right_in = [0.0_f32; 4];
        let mut left_out = [0.0_f32; 4];
        let mut right_out = [0.0_f32; 3];
        assert_eq!(
            stereo_frame_count([&left_in, &right_in], &[&mut left_out, &mut right_out]),
            None
        );
        let short_right = [0.0_f32; 2];
        let mut matched_left = [0.0_f32; 4];
        let mut matched_right = [0.0_f32; 4];
        assert_eq!(
            stereo_frame_count(
                [&left_in, &short_right],
                &[&mut matched_left, &mut matched_right]
            ),
            None
        );
    }

    #[kithara::test]
    fn checked_domains_keeps_index_bounds_units_and_mapping() {
        let domains = checked_domains([
            (0.0..=1.0, FxParamUnit::Ratio, FxParamMapping::Linear),
            (20.0..=20_000.0, FxParamUnit::Hertz, FxParamMapping::Log),
            (1.0..=8.0, FxParamUnit::Frames, FxParamMapping::Linear),
        ])
        .expect("finite ordered domains");
        let expected = [
            (0.0..=1.0, FxParamUnit::Ratio, Some(FxParamMapping::Linear)),
            (
                20.0..=20_000.0,
                FxParamUnit::Hertz,
                Some(FxParamMapping::Log),
            ),
            (1.0..=8.0, FxParamUnit::Frames, Some(FxParamMapping::Linear)),
        ];
        for (index, (descriptor, (range, unit, mapping))) in
            domains.iter().zip(expected).enumerate()
        {
            assert_eq!(descriptor.range(), &range, "index {index}");
            assert_eq!(descriptor.unit(), unit, "index {index}");
            assert_eq!(descriptor.mapping(), mapping, "index {index}");
            assert!(descriptor.contains(*range.start()) && descriptor.contains(*range.end()));
            assert!(!descriptor.contains(range.start() - 1.0));
            assert!(!descriptor.contains(range.end() + 1.0));
            assert!(!descriptor.contains(f64::NAN));
        }
        assert!(!domains[1].contains(0.0));
    }

    #[kithara::test]
    fn checked_domains_rejects_the_array_when_any_entry_is_invalid() {
        assert!(checked_domains([(0.0..=1.0, FxParamUnit::Hertz, FxParamMapping::Log)]).is_none());
        assert!(
            checked_domains([
                (0.0..=1.0, FxParamUnit::Ratio, FxParamMapping::Linear),
                (2.0..=1.0, FxParamUnit::Seconds, FxParamMapping::Linear),
            ])
            .is_none()
        );
    }
}
