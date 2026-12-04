//! Bounded MP4/ISO-BMFF box header representation and wire parser.

use crate::consts;

/// Maximum wire size in bytes of an MP4 box header (extended 64-bit form).
pub const MAX_BOX_HEADER_BYTES: usize = consts::LARGE_BOX_HEADER_BYTES;

/// Parsed wire bounds of one MP4 box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoxHeader {
    /// Four-character box type identifier.
    pub kind: [u8; 4],
    /// Byte offset where the box header begins.
    pub start: u64,
    /// Byte offset immediately after the box header where payload begins.
    pub payload_start: u64,
    /// Byte offset one past the last byte of the box.
    pub end: u64,
}

impl BoxHeader {
    /// Wire length in bytes of the parsed header (`8` or `16`).
    #[must_use]
    pub const fn header_len(&self) -> u64 {
        self.payload_start.saturating_sub(self.start)
    }

    /// Payload length in bytes following the header.
    #[must_use]
    pub const fn payload_len(&self) -> u64 {
        self.end.saturating_sub(self.payload_start)
    }
}

/// Result of parsing a candidate box header prefix from available bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxHeaderParse {
    /// Complete bounded header with resolved `end`.
    Header(BoxHeader),
    /// Wire size `0` with no known enclosing limit (`limit == None`).
    ToEnd {
        /// Four-character box type identifier.
        kind: [u8; 4],
        /// Byte offset where the box header begins.
        start: u64,
        /// Byte offset immediately after the 8-byte header.
        payload_start: u64,
    },
    /// More header bytes are required before the header can finish.
    Incomplete {
        /// Total prefix byte count required from `offset`.
        needed: usize,
    },
}

/// Invalid or truncated MP4 box header condition.
#[derive(Clone, Copy, Debug, derive_more::Display, derive_more::Error, PartialEq, Eq)]
pub enum BoxHeaderError {
    /// The known enclosing limit does not contain a complete header.
    #[display("truncated MP4 box header")]
    Truncated,
    /// Declared size is smaller than the wire header (`< 8` or `< 16`).
    #[display("MP4 box size is smaller than its header")]
    SizeSmallerThanHeader,
    /// Header offset arithmetic overflowed `u64`.
    #[display("MP4 box size overflow")]
    SizeOverflow,
    /// Declared box end exceeds the known enclosing limit.
    #[display("MP4 box extends past available bytes")]
    ExceedsLimit,
}

/// Parse an MP4 box header prefix starting at `offset`.
///
/// `bytes` holds the prefix bytes already available starting at `offset`,
/// and `limit` carries the known enclosing extent (file length or parent box
/// end) when one exists.
///
/// # Errors
///
/// Returns [`BoxHeaderError`] when `limit` cannot hold the header, the declared
/// box size is smaller than its header, offset addition overflows `u64`, or
/// the box extends past `limit`.
pub fn parse_box_header(
    bytes: &[u8],
    offset: u64,
    limit: Option<u64>,
) -> Result<BoxHeaderParse, BoxHeaderError> {
    if !fits_limit(offset, limit, consts::BOX_HEADER_LEN_U64) {
        return Err(BoxHeaderError::Truncated);
    }

    let &[b0, b1, b2, b3, k0, k1, k2, k3, ..] = bytes else {
        return Ok(BoxHeaderParse::Incomplete {
            needed: consts::BOX_HEADER_BYTES,
        });
    };
    let size32 = u32::from_be_bytes([b0, b1, b2, b3]);
    let kind = [k0, k1, k2, k3];

    match size32 {
        0 => {
            let payload_start = offset
                .checked_add(consts::BOX_HEADER_LEN_U64)
                .ok_or(BoxHeaderError::SizeOverflow)?;
            Ok(limit.map_or(
                BoxHeaderParse::ToEnd {
                    kind,
                    start: offset,
                    payload_start,
                },
                |end| {
                    BoxHeaderParse::Header(BoxHeader {
                        kind,
                        start: offset,
                        payload_start,
                        end,
                    })
                },
            ))
        }
        1 => {
            if !fits_limit(offset, limit, consts::LARGE_BOX_HEADER_LEN_U64) {
                return Err(BoxHeaderError::Truncated);
            }
            let &[l0, l1, l2, l3, l4, l5, l6, l7, ..] = &bytes[consts::BOX_HEADER_BYTES..] else {
                return Ok(BoxHeaderParse::Incomplete {
                    needed: consts::LARGE_BOX_HEADER_BYTES,
                });
            };
            let total_size = u64::from_be_bytes([l0, l1, l2, l3, l4, l5, l6, l7]);
            finish_bounded_header(
                kind,
                offset,
                consts::LARGE_BOX_HEADER_LEN_U64,
                total_size,
                limit,
            )
        }
        size => finish_bounded_header(
            kind,
            offset,
            consts::BOX_HEADER_LEN_U64,
            u64::from(size),
            limit,
        ),
    }
}

fn fits_limit(offset: u64, limit: Option<u64>, needed: u64) -> bool {
    limit.is_none_or(|end| end.checked_sub(offset).is_some_and(|rem| rem >= needed))
}

fn finish_bounded_header(
    kind: [u8; 4],
    start: u64,
    header_len: u64,
    total_size: u64,
    limit: Option<u64>,
) -> Result<BoxHeaderParse, BoxHeaderError> {
    if total_size < header_len {
        return Err(BoxHeaderError::SizeSmallerThanHeader);
    }
    let payload_start = start
        .checked_add(header_len)
        .ok_or(BoxHeaderError::SizeOverflow)?;
    let end = start
        .checked_add(total_size)
        .ok_or(BoxHeaderError::SizeOverflow)?;
    if limit.is_some_and(|bound| end > bound) {
        return Err(BoxHeaderError::ExceedsLimit);
    }
    Ok(BoxHeaderParse::Header(BoxHeader {
        kind,
        start,
        payload_start,
        end,
    }))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    fn regular_header(size: u32, kind: [u8; 4]) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&size.to_be_bytes());
        out[4..8].copy_from_slice(&kind);
        out
    }

    fn large_header(size: u64, kind: [u8; 4]) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[..4].copy_from_slice(&1u32.to_be_bytes());
        out[4..8].copy_from_slice(&kind);
        out[8..16].copy_from_slice(&size.to_be_bytes());
        out
    }

    #[kithara::test]
    fn parses_normal_eight_byte_header() {
        let bytes = regular_header(24, *b"moof");
        let parsed = parse_box_header(&bytes, 100, Some(200)).expect("header");
        let expected = BoxHeader {
            kind: *b"moof",
            start: 100,
            payload_start: 108,
            end: 124,
        };
        assert_eq!(parsed, BoxHeaderParse::Header(expected));
        assert_eq!(expected.header_len(), 8);
        assert_eq!(expected.payload_len(), 16);
    }

    #[kithara::test]
    fn parses_large_sixteen_byte_header_including_incremental_step() {
        let size = u64::from(u32::MAX) + 64;
        let bytes = large_header(size, *b"mdat");

        assert_eq!(
            parse_box_header(&bytes[..8], 16, None),
            Ok(BoxHeaderParse::Incomplete { needed: 16 })
        );
        assert_eq!(
            parse_box_header(&bytes[..15], 16, Some(16 + size)),
            Ok(BoxHeaderParse::Incomplete { needed: 16 })
        );

        let parsed = parse_box_header(&bytes, 16, Some(16 + size)).expect("large header");
        let expected = BoxHeader {
            kind: *b"mdat",
            start: 16,
            payload_start: 32,
            end: 16 + size,
        };
        assert_eq!(parsed, BoxHeaderParse::Header(expected));
        assert_eq!(expected.header_len(), 16);
        assert_eq!(expected.payload_len(), size - 16);
    }

    #[kithara::test]
    fn parses_size_to_end_with_known_and_unknown_extent() {
        let bytes = regular_header(0, *b"mdat");

        assert_eq!(
            parse_box_header(&bytes, 128, Some(512)),
            Ok(BoxHeaderParse::Header(BoxHeader {
                kind: *b"mdat",
                start: 128,
                payload_start: 136,
                end: 512,
            }))
        );
        assert_eq!(
            parse_box_header(&bytes, 128, None),
            Ok(BoxHeaderParse::ToEnd {
                kind: *b"mdat",
                start: 128,
                payload_start: 136,
            })
        );
    }

    #[kithara::test]
    fn incomplete_input_distinguishes_prefix_shortfall_from_truncation() {
        let bytes = regular_header(16, *b"moov");
        for len in 0..8 {
            assert_eq!(
                parse_box_header(&bytes[..len], 0, None),
                Ok(BoxHeaderParse::Incomplete { needed: 8 })
            );
            assert_eq!(
                parse_box_header(&bytes[..len], 0, Some(8)),
                Ok(BoxHeaderParse::Incomplete { needed: 8 })
            );
        }
    }

    #[kithara::test]
    fn truncated_headers_when_limit_cannot_hold_header_are_rejected() {
        let bytes = regular_header(16, *b"moov");
        assert_eq!(
            parse_box_header(&bytes[..7], 10, Some(17)),
            Err(BoxHeaderError::Truncated)
        );
        assert_eq!(
            parse_box_header(&[], 10, Some(9)),
            Err(BoxHeaderError::Truncated)
        );

        let large = large_header(24, *b"moof");
        assert_eq!(
            parse_box_header(&large[..15], 10, Some(25)),
            Err(BoxHeaderError::Truncated)
        );
    }

    #[kithara::test]
    fn rejects_invalid_minimum_sizes() {
        for bad_small in 2u32..8 {
            let bytes = regular_header(bad_small, *b"junk");
            assert_eq!(
                parse_box_header(&bytes, 0, None),
                Err(BoxHeaderError::SizeSmallerThanHeader)
            );
        }
        for bad_large in [0u64, 1, 8, 15] {
            let bytes = large_header(bad_large, *b"junk");
            assert_eq!(
                parse_box_header(&bytes, 0, None),
                Err(BoxHeaderError::SizeSmallerThanHeader)
            );
        }
    }

    #[kithara::test]
    fn rejects_arithmetic_overflow_and_exceeding_limit() {
        let normal = regular_header(16, *b"free");
        assert_eq!(
            parse_box_header(&normal, u64::MAX - 4, None),
            Err(BoxHeaderError::SizeOverflow)
        );

        let to_end = regular_header(0, *b"mdat");
        assert_eq!(
            parse_box_header(&to_end, u64::MAX - 4, None),
            Err(BoxHeaderError::SizeOverflow)
        );

        let large_overflow = large_header(u64::MAX, *b"mdat");
        assert_eq!(
            parse_box_header(&large_overflow, 8, None),
            Err(BoxHeaderError::SizeOverflow)
        );

        let exceed_regular = regular_header(32, *b"free");
        assert_eq!(
            parse_box_header(&exceed_regular, 10, Some(41)),
            Err(BoxHeaderError::ExceedsLimit)
        );

        let exceed_large = large_header(40, *b"free");
        assert_eq!(
            parse_box_header(&exceed_large, 10, Some(49)),
            Err(BoxHeaderError::ExceedsLimit)
        );
    }
}
