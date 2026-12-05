use kithara_blob::{BlobError, Reader, Writer, deflate, inflate};

use crate::consts;

pub(crate) fn write_frame(out: &mut Vec<u8>, magic: [u8; 4], body: &[u8]) -> Result<(), BlobError> {
    if body.len() > consts::MAX_DECODED_ANALYSIS_BYTES {
        return Err(BlobError::TooLarge);
    }
    let encoded = deflate(body)?;
    let mut writer = Writer::new(out);
    writer.write_header(magic, 1);
    writer.write_u32(u32::try_from(body.len()).map_err(|_| BlobError::TooLarge)?);
    writer.write_bytes(&encoded);
    Ok(())
}

pub(crate) fn read_frame(bytes: &[u8], magic: [u8; 4]) -> Result<Vec<u8>, BlobError> {
    let mut reader = Reader::new(bytes);
    let flags = reader.read_header(magic, 1)?;
    let decoded_len = reader.read_u32()? as usize;
    if decoded_len > consts::MAX_DECODED_ANALYSIS_BYTES {
        return Err(BlobError::TooLarge);
    }
    let body = reader.read_slice(reader.remaining())?;
    if flags == 1 {
        inflate(body, decoded_len, consts::MAX_DECODED_ANALYSIS_BYTES)
    } else if body.len() == decoded_len {
        Ok(body.to_vec())
    } else {
        Err(BlobError::Corrupt)
    }
}
