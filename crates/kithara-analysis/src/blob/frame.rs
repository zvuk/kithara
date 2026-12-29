use kithara_blob::{BlobError, Reader, Writer, deflate, inflate};

use crate::consts;

pub(crate) fn write_frame(out: &mut Vec<u8>, magic: [u8; 4], body: &[u8]) -> Result<(), BlobError> {
    if body.len() > consts::MAX_DECODED_ANALYSIS_BYTES {
        return Err(BlobError::TooLarge);
    }
    let encoded = deflate(body)?;
    let (flags, payload) = if encoded.len() < body.len() {
        (1, encoded.as_slice())
    } else {
        (0, body)
    };
    let mut writer = Writer::new(out);
    writer.write_header(magic, flags);
    writer.write_u32(u32::try_from(body.len()).map_err(|_| BlobError::TooLarge)?);
    writer.write_bytes(payload);
    Ok(())
}

pub(crate) fn read_frame(bytes: &[u8], magic: [u8; 4]) -> Result<Vec<u8>, BlobError> {
    read_bounded_frame(bytes, magic, consts::MAX_DECODED_ANALYSIS_BYTES)
}

pub(super) fn read_bounded_frame(
    bytes: &[u8],
    magic: [u8; 4],
    ceiling: usize,
) -> Result<Vec<u8>, BlobError> {
    let mut reader = Reader::new(bytes);
    let flags = reader.read_header(magic, 1)?;
    let decoded_len = reader.read_u32()? as usize;
    if decoded_len > ceiling {
        return Err(BlobError::TooLarge);
    }
    let body = reader.read_slice(reader.remaining())?;
    if flags == 1 {
        inflate(body, decoded_len, ceiling)
    } else if body.len() == decoded_len {
        Ok(body.to_vec())
    } else {
        Err(BlobError::Corrupt)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn compression_is_used_only_when_it_shrinks_the_body() {
        for (body, flags) in [
            (Vec::new(), 0),
            (vec![0x42], 0),
            ((0..=255).collect(), 0),
            (vec![0; 4096], 1),
        ] {
            for magic in [*b"KAD\0", *b"KAR\0"] {
                let mut bytes = Vec::new();
                write_frame(&mut bytes, magic, &body).unwrap();
                let mut reader = Reader::new(&bytes);
                assert_eq!(reader.read_header(magic, 1).unwrap(), flags);
                assert_eq!(reader.read_u32().unwrap() as usize, body.len());
                assert!(reader.remaining() <= body.len());
                assert_eq!(read_frame(&bytes, magic).unwrap(), body);
                for cut in 0..bytes.len() {
                    assert!(read_frame(&bytes[..cut], magic).is_err());
                }
                bytes.push(0);
                assert!(read_frame(&bytes, magic).is_err());
            }
        }
    }
}
