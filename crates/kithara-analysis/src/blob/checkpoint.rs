use super::{
    BlobError, Reader, Writer,
    frame::{read_bounded_frame, write_frame},
};

mod consts {
    pub(super) const PAGE: usize = crate::consts::MAX_DECODED_ANALYSIS_BYTES / 2;
    pub(super) const RESUME: [u8; 4] = *b"KAR\0";
    pub(super) const SEGMENTED: [u8; 4] = *b"KAS\0";
}

pub(crate) fn write(out: &mut Vec<u8>, body: &[u8]) -> Result<(), BlobError> {
    if body.len() <= consts::PAGE {
        return write_frame(out, consts::RESUME, body);
    }
    let (first, tail) = body.split_at(consts::PAGE);
    let mut frame = Vec::new();
    write_frame(&mut frame, consts::RESUME, first)?;
    let mut writer = Writer::new(out);
    writer.write_header(consts::SEGMENTED, 0);
    writer.write_len(body.len());
    writer.write_len(frame.len());
    writer.write_bytes(&frame);
    for page in tail.chunks(consts::PAGE) {
        writer.write_len(page.len());
        writer.write_bytes(page);
    }
    Ok(())
}

pub(crate) fn read(bytes: &[u8]) -> Result<Vec<u8>, BlobError> {
    if !bytes.starts_with(&consts::SEGMENTED) {
        return read_bounded_frame(bytes, consts::RESUME, consts::PAGE);
    }
    let mut reader = Reader::new(bytes);
    reader.read_header(consts::SEGMENTED, 0)?;
    let len = reader.read_len()?;
    let first = reader.read_section()?;
    let tail = len.checked_sub(consts::PAGE).ok_or(BlobError::Corrupt)?;
    let headers = tail.div_ceil(consts::PAGE) * size_of::<u64>();
    if tail == 0 || tail.checked_add(headers) != Some(reader.remaining()) {
        return Err(BlobError::Corrupt);
    }
    let mut body = read_bounded_frame(first, consts::RESUME, consts::PAGE)?;
    if body.len() != consts::PAGE {
        return Err(BlobError::Corrupt);
    }
    body.try_reserve_exact(tail)
        .map_err(|_| BlobError::TooLarge)?;
    while body.len() < len {
        let page = reader.read_section()?;
        if page.len() != consts::PAGE.min(len - body.len()) {
            return Err(BlobError::Corrupt);
        }
        body.extend_from_slice(page);
    }
    reader.finish()?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(timeout(Long))]
    fn segmented_checkpoint_enforces_lengths_before_expansion() {
        let mut bytes = Vec::new();
        let body = vec![0x25; consts::PAGE + 3];
        write(&mut bytes, &body).unwrap();
        assert!(read(&bytes).unwrap() == body);
        let mut reader = Reader::new(&bytes);
        reader.read_header(consts::SEGMENTED, 0).unwrap();
        assert_eq!(reader.read_len().unwrap(), body.len());
        reader.read_section().unwrap();
        let tail = bytes.len() - reader.remaining();
        for end in [0, 4, 8, 16, tail, bytes.len() - 1] {
            assert!(read(&bytes[..end]).is_err());
        }
        bytes.push(0);
        assert!(matches!(read(&bytes), Err(BlobError::Corrupt)));
        bytes.pop();
        bytes[tail..tail + 8].copy_from_slice(&2_u64.to_le_bytes());
        assert!(matches!(read(&bytes), Err(BlobError::Corrupt)));
        bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(matches!(read(&bytes), Err(BlobError::Corrupt)));
    }
}
