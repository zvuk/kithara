use crate::{I24, RoundNearest, Sample, U24};

macro_rules! exact_pairs {
    ($dst:ty; $($src:ty),+) => {
        $(impl From<Sample<$src>> for Sample<$dst> {
            #[inline]
            fn from(source: Sample<$src>) -> Self {
                source
                    .try_convert(RoundNearest)
                    .expect("invariant: exact default-policy PCM pair")
            }
        })+
    };
}

exact_pairs!(i8; u8);
exact_pairs!(u8; i8);
exact_pairs!(i16; i8, u8, u16);
exact_pairs!(u16; i8, u8, i16);
exact_pairs!(I24; i8, u8, i16, u16, U24);
exact_pairs!(U24; i8, u8, i16, u16, I24);
exact_pairs!(i32; i8, u8, i16, u16, I24, U24, u32);
exact_pairs!(u32; i8, u8, i16, u16, I24, U24, i32);
exact_pairs!(i64; i8, u8, i16, u16, I24, U24, i32, u32, u64);
exact_pairs!(u64; i8, u8, i16, u16, I24, U24, i32, u32, i64);
exact_pairs!(f32; i8, u8, i16, u16, I24, U24);
exact_pairs!(f64; i8, u8, i16, u16, I24, U24, i32, u32, f32);
