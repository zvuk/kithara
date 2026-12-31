use std::any::{Any, TypeId};

use kithara_platform::sync::Arc;
use kithara_sample::{
    ConvertFrom, I24, RoundNearest, Sample, SampleDomain::Float, SamplePolicy, SampleRepr,
    Truncate, U24,
};
use kithara_signal::PlaneStorage;

use super::Page;
use crate::{CacheElement, CacheError, MaterializationKey};

/// Quantization law requested for off-RT cross-format preparation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConversionPolicy {
    #[default]
    Exact,
    RoundNearest,
    Truncate,
}

/// Recorded conversion law applied during off-RT preparation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConversionLaw {
    #[default]
    Identity,
    Exact,
    RoundNearest,
    Truncate,
}

/// Provenance of one prepared representation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct ConversionProvenance {
    #[field(get, copy)]
    pub(crate) law: ConversionLaw,
    #[field(get, copy)]
    pub(crate) precision_loss: bool,
}

/// Prepare a destination cache element from a source scalar off RT.
pub trait SamplePrepare<Src>: CacheElement {
    /// Admit `policy` for this source and destination pair.
    /// # Errors
    /// Returns [`CacheError::UnsupportedPreparation`] for unavailable or unauthorized pairs.
    fn authorize(_policy: ConversionPolicy) -> Result<ConversionProvenance, CacheError> {
        Err(CacheError::UnsupportedPreparation)
    }

    /// Convert one validated source scalar with `policy`.
    /// # Errors
    /// Returns an error if the pair is unsupported or the destination policy rejects the value.
    fn convert_sample(_source: Src, _policy: ConversionPolicy) -> Result<Self, CacheError> {
        Err(CacheError::UnsupportedPreparation)
    }
}

trait Scalar: CacheElement {
    type Checked;
    type Repr: SampleRepr;

    fn checked(self) -> Result<Self::Checked, CacheError>;
    fn unpack(value: Self::Checked) -> Self;
}

impl Scalar for f32 {
    type Checked = Sample<Self>;
    type Repr = Self;

    fn checked(self) -> Result<Self::Checked, CacheError> {
        Sample::new(self).map_err(|_| CacheError::Sample)
    }

    fn unpack(value: Self::Checked) -> Self {
        value.get()
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> Scalar for Sample<T, P>
where
    Self: CacheElement,
{
    type Checked = Self;
    type Repr = T;

    fn checked(self) -> Result<Self, CacheError> {
        Ok(self)
    }

    fn unpack(value: Self) -> Self {
        value
    }
}

trait TruncateFrom<S>: Sized {
    fn truncate(_: S) -> Result<Self, CacheError> {
        Err(CacheError::UnsupportedPreparation)
    }
}

impl<S, P: SamplePolicy<f32>> TruncateFrom<S> for Sample<f32, P> {}
impl<S, P: SamplePolicy<f64>> TruncateFrom<S> for Sample<f64, P> {}

macro_rules! integer_destinations {
    ($($dst:ty),+) => {$(
        impl<S, P: SamplePolicy<$dst>> TruncateFrom<S> for Sample<$dst, P>
        where
            Self: ConvertFrom<S, Truncate>,
        {
            fn truncate(source: S) -> Result<Self, CacheError> {
                Self::convert_from(source, Truncate).map_err(|_| CacheError::Sample)
            }
        }
    )+};
}

integer_destinations!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);

fn loses_precision<S: SampleRepr, D: SampleRepr>() -> bool {
    match (S::DOMAIN == Float, D::DOMAIN == Float) {
        (true, false) => true,
        (false, true) if D::BIT_DEPTH == f32::BIT_DEPTH => {
            u32::from(S::BIT_DEPTH) > f32::MANTISSA_DIGITS
        }
        (false, true) => u32::from(S::BIT_DEPTH) > f64::MANTISSA_DIGITS,
        _ => S::BIT_DEPTH > D::BIT_DEPTH,
    }
}

impl<S: Scalar, D: Scalar> SamplePrepare<S> for D
where
    D::Checked: ConvertFrom<S::Checked, RoundNearest> + TruncateFrom<S::Checked>,
{
    fn authorize(policy: ConversionPolicy) -> Result<ConversionProvenance, CacheError> {
        let precision_loss = loses_precision::<S::Repr, D::Repr>();
        let law = match policy {
            ConversionPolicy::Truncate if <D::Repr as SampleRepr>::DOMAIN == Float => {
                return Err(CacheError::UnsupportedPreparation);
            }
            _ if TypeId::of::<S>() == TypeId::of::<D>() => ConversionLaw::Identity,
            _ if !precision_loss => ConversionLaw::Exact,
            ConversionPolicy::Exact => return Err(CacheError::UnsupportedPreparation),
            ConversionPolicy::RoundNearest => ConversionLaw::RoundNearest,
            ConversionPolicy::Truncate => ConversionLaw::Truncate,
        };
        Ok(ConversionProvenance {
            law,
            precision_loss,
        })
    }

    fn convert_sample(source: S, policy: ConversionPolicy) -> Result<Self, CacheError> {
        let provenance = <Self as SamplePrepare<S>>::authorize(policy)?;
        let checked = source.checked()?;
        let value = match provenance.law {
            ConversionLaw::Truncate => TruncateFrom::truncate(checked)?,
            _ => {
                ConvertFrom::convert_from(checked, RoundNearest).map_err(|_| CacheError::Sample)?
            }
        };
        Ok(Self::unpack(value))
    }
}

pub(crate) type DerivedId = (MaterializationKey, TypeId, ConversionLaw, usize);

pub(crate) struct AnyPage {
    pub(crate) touched: u64,
    pub(crate) bytes: usize,
    pub(crate) owner: Option<u64>,
    page: Arc<dyn Any + Send + Sync>,
}

impl AnyPage {
    pub(crate) fn new<B: PlaneStorage + Send + Sync + 'static>(
        page: Arc<Page<B>>,
        owner: Option<u64>,
        touched: u64,
    ) -> Self {
        let bytes = super::page_bytes(&page.samples);
        Self {
            touched,
            bytes,
            owner,
            page,
        }
    }

    pub(crate) fn clone_arc<B: PlaneStorage + Send + Sync + 'static>(
        &self,
    ) -> Option<Arc<Page<B>>> {
        Arc::clone(&self.page).downcast().ok()
    }

    pub(crate) fn is_unpinned(&self) -> bool {
        Arc::strong_count(&self.page) == 1
    }
}
