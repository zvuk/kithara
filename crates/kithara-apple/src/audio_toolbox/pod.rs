use std::{mem::size_of, ptr};

use super::sys::{
    AudioBytePacketTranslation, AudioConverterPrimeInfo, AudioFilePacketTableInfo,
    AudioFormatListItem, AudioStreamBasicDescription, AudioStreamPacketDescription,
};

pub trait ApplePod: Copy + Default {}

impl ApplePod for AudioFilePacketTableInfo {}
impl ApplePod for AudioStreamPacketDescription {}
impl ApplePod for AudioStreamBasicDescription {}
impl ApplePod for AudioBytePacketTranslation {}
impl ApplePod for AudioConverterPrimeInfo {}
impl ApplePod for AudioFormatListItem {}
impl ApplePod for super::sys::AudioFormatInfo {}
impl ApplePod for u32 {}
impl ApplePod for u64 {}
impl ApplePod for i64 {}

#[must_use]
pub fn pod_from_prefix<T>(bytes: &[u8]) -> Option<T>
where
    T: ApplePod,
{
    if bytes.len() < size_of::<T>() {
        return None;
    }
    let mut value = T::default();
    // SAFETY: value is initialized POD storage.
    // SAFETY: bytes has at least the number of bytes copied into it.
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            ptr::from_mut(&mut value).cast::<u8>(),
            size_of::<T>(),
        );
    }
    Some(value)
}

#[must_use]
pub fn pod_to_vec<T>(value: &T) -> Vec<u8>
where
    T: ApplePod,
{
    let mut out = vec![0_u8; size_of::<T>()];
    let written = pod_write_to_slice(value, &mut out);
    debug_assert!(written);
    out
}

#[must_use]
pub const fn pod_write_to_slice<T>(value: &T, out: &mut [u8]) -> bool
where
    T: ApplePod,
{
    if out.len() < size_of::<T>() {
        return false;
    }
    // SAFETY: value is POD and out has at least size_of::<T>() bytes.
    unsafe {
        ptr::copy_nonoverlapping(
            ptr::from_ref(value).cast::<u8>(),
            out.as_mut_ptr(),
            size_of::<T>(),
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::pod_to_vec;

    #[kithara::test(platform = apple, native)]
    fn pod_to_vec_returns_the_value_bytes() {
        let value = 0x0102_0304_0506_0708_u64;
        assert_eq!(pod_to_vec(&value), value.to_ne_bytes());
    }
}
