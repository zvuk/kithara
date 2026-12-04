use std::io::ErrorKind;

use kithara_bufpool::{ByteBuffer, HasPool, PoolRegion};
use kithara_mp4::{BoxHeader, BoxHeaderParse, MAX_BOX_HEADER_BYTES, parse_box_header};

use super::{Mp4MetadataError, parse::invalid};
use crate::traits::DecoderInput;

pub(super) fn next_box(
    reader: &mut dyn DecoderInput,
    end: Option<u64>,
) -> Result<Option<BoxHeader>, Mp4MetadataError> {
    let start = reader.stream_position()?;
    if end.is_some_and(|limit| start >= limit) {
        return Ok(None);
    }

    let mut buf = [0u8; MAX_BOX_HEADER_BYTES];
    let mut filled = 0usize;
    loop {
        match parse_box_header(&buf[..filled], start, end)
            .map_err(|error| invalid(error.to_string()))?
        {
            BoxHeaderParse::Header(header) => return Ok(Some(header)),
            BoxHeaderParse::ToEnd { .. } => return Ok(None),
            BoxHeaderParse::Incomplete { needed } => {
                if needed <= filled || needed > buf.len() {
                    return Err(invalid("truncated MP4 box header"));
                }
                let read = read_prefix(reader, &mut buf[filled..needed])?;
                if filled == 0 && read == 0 && end.is_none() {
                    return Ok(None);
                }
                filled += read;
                if filled < needed {
                    return Err(invalid("truncated MP4 box header"));
                }
            }
        }
    }
}

fn read_prefix(
    reader: &mut dyn DecoderInput,
    mut buf: &mut [u8],
) -> Result<usize, Mp4MetadataError> {
    let want = buf.len();
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => break,
            Ok(read) => buf = &mut buf[read..],
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(want - buf.len())
}

pub(super) fn read_payload<S>(
    reader: &mut dyn DecoderInput,
    end: u64,
    label: &str,
    pools: &PoolRegion<S>,
) -> Result<ByteBuffer, Mp4MetadataError>
where
    S: HasPool<u8>,
{
    let start = reader.stream_position()?;
    let payload_len = end
        .checked_sub(start)
        .and_then(|payload_len| usize::try_from(payload_len).ok())
        .ok_or_else(|| invalid(format!("{label} payload range underflow")))?;

    let mut payload = pools.get_with_len::<u8>(payload_len)?;
    reader.read_exact(&mut payload)?;
    Ok(payload)
}
