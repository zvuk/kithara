use std::io::{Read, Write};

use flate2::{Compression, bufread::DeflateDecoder, write::DeflateEncoder};

use crate::BlobError;

/// Compress a byte body with portable raw DEFLATE.
///
/// # Errors
/// Returns corruption if the compressor cannot complete the stream.
pub fn deflate(bytes: &[u8]) -> Result<Vec<u8>, BlobError> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).map_err(|_| BlobError::Corrupt)?;
    encoder.finish().map_err(|_| BlobError::Corrupt)
}

/// Inflate exactly `decoded_len` bytes, checking the ceiling before allocation.
///
/// # Errors
/// Rejects oversized claims, incomplete streams, trailing input and size mismatches.
pub fn inflate(bytes: &[u8], decoded_len: usize, ceiling: usize) -> Result<Vec<u8>, BlobError> {
    if decoded_len > ceiling {
        return Err(BlobError::TooLarge);
    }
    let limit = u64::try_from(decoded_len).map_err(|_| BlobError::TooLarge)?;
    let mut decoder = DeflateDecoder::new(bytes);
    let mut decoded = Vec::with_capacity(decoded_len);
    decoder
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut decoded)
        .map_err(|_| BlobError::Corrupt)?;
    if decoded.len() != decoded_len || decoder.total_in() != bytes.len() as u64 {
        return Err(BlobError::Corrupt);
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn an_empty_incomplete_stream_is_not_a_complete_empty_body() {
        let encoded = deflate(&[]).unwrap();
        assert_eq!(inflate(&encoded, 0, 100).unwrap(), Vec::<u8>::new());
        assert!(inflate(&encoded[..encoded.len() - 1], 0, 100).is_err());
    }

    #[kithara::test]
    fn deflate_is_bounded_exact_and_rejects_truncation() {
        let input = vec![0x5a; 100_000];
        let encoded = deflate(&input).unwrap();
        assert!(encoded.len() < input.len() / 100);
        assert_eq!(inflate(&encoded, input.len(), 100_000).unwrap(), input);
        assert!(matches!(
            inflate(&encoded, 100_001, 100_000),
            Err(BlobError::TooLarge)
        ));
        for declared in [0, 1, 99_999, 100_001] {
            assert!(inflate(&encoded, declared, 100_001).is_err());
        }
        for cut in 0..encoded.len() {
            assert!(inflate(&encoded[..cut], input.len(), 100_000).is_err());
        }
        let mut trailing = encoded;
        trailing.push(0);
        assert!(inflate(&trailing, input.len(), 100_000).is_err());
    }
}
