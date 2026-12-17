mod pcm16;
#[cfg(test)]
mod tests;

pub(in crate::backend) use pcm16::{decode_kernel, decode_scalar, encode_kernel, encode_scalar};
