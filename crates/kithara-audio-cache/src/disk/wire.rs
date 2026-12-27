use kithara_assets::LayoutHasher;
use kithara_sample::{
    Bounded, Finite, FullScale, I24, IntOffset, RatioBound, Sample, SamplePolicy, SampleRepr, U24,
};
use kithara_signal::{AudioSpec, PlaneStorage};

use crate::CacheError;

/// Stable PCM wire representation. Custom formats can remain RAM-only.
pub trait WireRepr: SampleRepr {
    /// Versioned representation tag.
    const TAG: u8;

    /// Wire bytes per scalar.
    const WIDTH: usize;

    /// Decode one wire scalar.
    /// # Errors
    /// Returns an error for an invalid byte length or scalar encoding.
    fn decode(bytes: &[u8]) -> Result<Self::Raw, CacheError>;

    /// Write one little-endian scalar.
    /// Output must contain exactly [`Self::WIDTH`] bytes.
    fn encode(raw: Self::Raw, output: &mut [u8]);
}

macro_rules! native_wire {
    ($($ty:ty => $tag:expr),+ $(,)?) => {$(
        impl WireRepr for $ty {
            const TAG: u8 = $tag;
            const WIDTH: usize = size_of::<Self>();
            fn decode(b: &[u8]) -> Result<Self, CacheError> { Ok(Self::from_le_bytes(b.try_into().map_err(|_| CacheError::DiskPage)?)) }
            fn encode(raw: Self, out: &mut [u8]) { out.copy_from_slice(&raw.to_le_bytes()); }
        }
    )+};
}

native_wire!(f32 => 1, f64 => 2, i8 => 3, u8 => 4, i16 => 5, u16 => 6, i32 => 7, u32 => 8, i64 => 9, u64 => 10);

macro_rules! pcm24_wire {
    ($($ty:ty => ($raw:ty, $tag:expr)),+ $(,)?) => {$(
        impl WireRepr for $ty {
            const TAG: u8 = $tag;
            const WIDTH: usize = size_of::<u32>() - 1;
            fn decode(b: &[u8]) -> Result<$raw, CacheError> { Ok(Self::from_le_bytes(b.try_into().map_err(|_| CacheError::DiskPage)?).get()) }
            fn encode(raw: $raw, out: &mut [u8]) { out.copy_from_slice(&raw.to_le_bytes()[..Self::WIDTH]); }
        }
    )+};
}

pcm24_wire!(I24 => (i32, 11), U24 => (u32, 12));

/// Policy descriptor for stable disk identity. No Rust type IDs are persisted.
pub trait WirePolicy<T: SampleRepr>: SamplePolicy<T> {
    /// Encode the policy and every bound parameter.
    fn descriptor() -> Vec<u8>;
}

impl<T: SampleRepr> WirePolicy<T> for Finite
where
    Self: SamplePolicy<T>,
{
    fn descriptor() -> Vec<u8> {
        vec![1]
    }
}

impl<T: SampleRepr> WirePolicy<T> for FullScale
where
    Self: SamplePolicy<T>,
{
    fn descriptor() -> Vec<u8> {
        vec![2]
    }
}

impl<T: SampleRepr, const N: u16, const D: u16> WirePolicy<T> for Bounded<RatioBound<N, D>>
where
    Self: SamplePolicy<T>,
{
    fn descriptor() -> Vec<u8> {
        let ([n0, n1], [d0, d1]) = (N.to_le_bytes(), D.to_le_bytes());
        vec![3, n0, n1, d0, d1]
    }
}

impl<T: SampleRepr, const N: u64> WirePolicy<T> for Bounded<IntOffset<N>>
where
    Self: SamplePolicy<T>,
{
    fn descriptor() -> Vec<u8> {
        let [b0, b1, b2, b3, b4, b5, b6, b7] = N.to_le_bytes();
        vec![4, b0, b1, b2, b3, b4, b5, b6, b7]
    }
}

/// Validated encoding functions for one scalar and range policy.
#[derive(Clone)]
#[non_exhaustive]
pub struct DiskCodec<E> {
    pub(crate) descriptor: Vec<u8>,
    pub(crate) decode: fn(&[u8]) -> Result<E, CacheError>,
    pub(crate) encode: fn(E, &mut [u8]),
    pub(crate) width: usize,
}

impl DiskCodec<f32> {
    /// Numerical graph f32 encoding. Reload rejects non-finite values.
    #[must_use]
    pub fn graph_f32() -> Self {
        let decode = |b: &[u8]| {
            f32::decode(b).and_then(|v| v.is_finite().then_some(v).ok_or(CacheError::Sample))
        };
        Self {
            decode,
            descriptor: vec![1, 0, 1],
            encode: f32::encode,
            width: f32::WIDTH,
        }
    }
}

impl<T: WireRepr, P: WirePolicy<T>> DiskCodec<Sample<T, P>> {
    /// Build a typed encoding after checking policy and equilibrium validity.
    ///
    /// # Errors
    /// Returns an error for an invalid policy, silence value, or wire width.
    pub fn pcm() -> Result<Self, CacheError> {
        const MAX_WIDTH: usize = 4096;

        if T::WIDTH == 0 || T::WIDTH > MAX_WIDTH {
            return Err(CacheError::Configuration);
        }
        Sample::<T, P>::silence().map_err(|_| CacheError::Sample)?;
        let mut descriptor = vec![1, 1, T::TAG];
        descriptor.extend(P::descriptor());
        let decode = |b: &[u8]| Sample::new(T::decode(b)?).map_err(|_| CacheError::Sample);
        Ok(Self {
            descriptor,
            decode,
            encode: |v, b| T::encode(v.get(), b),
            width: T::WIDTH,
        })
    }
}

pub(crate) fn spec_hash<B: PlaneStorage>(
    s: AudioSpec,
    f: usize,
    c: Option<&DiskCodec<B::Element>>,
) -> String {
    let mut h = LayoutHasher::new(b"kithara-audio-pages-v2-source-geometry");
    h.update_bytes(&s.sample_rate.get().to_le_bytes());
    h.update_bytes(&s.channels().to_le_bytes());
    h.update_bytes(
        &s.layout
            .speakers()
            .map_or(0_u16, |speakers| speakers.bits())
            .to_le_bytes(),
    );
    h.update_len(f);
    h.update_field(c.map_or_else(
        || std::any::type_name::<B::Element>().as_bytes(),
        |x| &x.descriptor,
    ));
    h.finish()
}
