use std::str;

use super::{BlobError, MAX_PREALLOC};

/// Little-endian cursor reader over a byte slice.
pub struct Reader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> Reader<'a> {
    #[must_use]
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    /// Preallocate for `count` items without trusting an untrusted length.
    #[must_use]
    pub fn capacity_for(count: usize) -> usize {
        count.min(MAX_PREALLOC)
    }

    /// Succeed only if the whole blob was consumed.
    ///
    /// # Errors
    ///
    /// Errors if any byte is left unread.
    pub const fn finish(&self) -> Result<(), BlobError> {
        if self.cursor == self.bytes.len() {
            Ok(())
        } else {
            Err(BlobError::Corrupt)
        }
    }

    /// # Errors
    ///
    /// Errors if fewer than `N` bytes are left.
    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], BlobError> {
        let end = self.cursor.checked_add(N).ok_or(BlobError::Corrupt)?;
        let chunk = self.bytes.get(self.cursor..end).ok_or(BlobError::Corrupt)?;
        let mut out = [0u8; N];
        out.copy_from_slice(chunk);
        self.cursor = end;
        Ok(out)
    }

    /// # Errors
    ///
    /// Errors if the byte is neither zero nor one.
    pub fn read_bool(&mut self) -> Result<bool, BlobError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(BlobError::Corrupt),
        }
    }

    /// Read a length prefix, rejecting a count whose fixed-size items cannot
    /// fit in what is left. This is the bound that keeps a corrupt length from
    /// driving an unbounded read loop.
    ///
    /// # Errors
    ///
    /// Errors if the blob ends early or the count cannot fit in what is left.
    pub fn read_count(&mut self, item_bytes: usize) -> Result<usize, BlobError> {
        let count = self.read_len()?;
        if count.saturating_mul(item_bytes) > self.remaining() {
            return Err(BlobError::Corrupt);
        }
        Ok(count)
    }

    /// # Errors
    ///
    /// Errors if fewer than four bytes are left.
    pub fn read_f32(&mut self) -> Result<f32, BlobError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    /// # Errors
    ///
    /// Errors if fewer than eight bytes are left.
    pub fn read_f64(&mut self) -> Result<f64, BlobError> {
        Ok(f64::from_le_bytes(self.read_array::<8>()?))
    }

    delegate::delegate! {
        to self {
            /// Read a `u64` length prefix as a `usize`.
            ///
            /// # Errors
            ///
            /// Errors if the blob ends early or the length exceeds `usize`.
            #[expr(usize::try_from($?).map_err(|_| BlobError::Corrupt))]
            #[call(read_u64)]
            pub fn read_len(&mut self) -> Result<usize, BlobError>;
            /// # Errors
            /// Rejects a truncated integer.
            #[expr(Ok(u16::from_le_bytes($?)))]
            #[call(read_array)]
            pub fn read_u16(&mut self) -> Result<u16, BlobError>;
        }
    }

    /// # Errors
    ///
    /// Errors if the blob ends early or the presence flag is not a boolean.
    pub fn read_optional_u64(&mut self) -> Result<Option<u64>, BlobError> {
        let present = self.read_bool()?;
        let value = self.read_u64()?;
        Ok(present.then_some(value))
    }

    /// Read a `u64` that must be strictly greater than the previous one.
    ///
    /// # Errors
    ///
    /// Errors if the blob ends early or the value does not exceed `previous`.
    pub fn read_ordered(&mut self, previous: Option<u64>) -> Result<u64, BlobError> {
        let value = self.read_u64()?;
        if previous.is_some_and(|previous| previous >= value) {
            Err(BlobError::Corrupt)
        } else {
            Ok(value)
        }
    }

    /// Read a length-prefixed `f32` series.
    ///
    /// # Errors
    ///
    /// Errors if the blob ends early or the count exceeds what is left.
    pub fn read_samples(&mut self) -> Result<Box<[f32]>, BlobError> {
        let count = self.read_count(size_of::<f32>())?;
        (0..count).map(|_| self.read_f32()).collect()
    }

    /// # Errors
    ///
    /// Errors if the blob ends before the section it announces.
    pub fn read_section(&mut self) -> Result<&'a [u8], BlobError> {
        let len = self.read_len()?;
        self.read_slice(len)
    }

    /// Read exactly `len` bytes without allocating.
    ///
    /// # Errors
    /// Rejects a length that exceeds the remaining input.
    pub fn read_slice(&mut self, len: usize) -> Result<&'a [u8], BlobError> {
        let end = self.cursor.checked_add(len).ok_or(BlobError::Corrupt)?;
        let slice = self.bytes.get(self.cursor..end).ok_or(BlobError::Corrupt)?;
        self.cursor = end;
        Ok(slice)
    }

    /// # Errors
    ///
    /// Errors if the blob ends early or the bytes are not UTF-8.
    pub fn read_str(&mut self) -> Result<String, BlobError> {
        let len = usize::try_from(self.read_u32()?).map_err(|_| BlobError::Corrupt)?;
        let raw = self.read_slice(len)?;
        str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| BlobError::Corrupt)
    }

    /// # Errors
    ///
    /// Errors if fewer than four bytes are left.
    pub fn read_u32(&mut self) -> Result<u32, BlobError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    /// Read a canonical unsigned LEB128 integer.
    ///
    /// # Errors
    /// Rejects truncation, overflow and redundant high zero groups.
    pub fn read_varint(&mut self) -> Result<u64, BlobError> {
        let mut value = 0;
        for shift in (0..70).step_by(7) {
            let byte = self.read_u8()?;
            if shift == 63 && byte > 1 || shift > 0 && byte == 0 {
                return Err(BlobError::Corrupt);
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(BlobError::Corrupt)
    }

    /// Read fresh magic, v1 and flags, refusing legacy headers before their body.
    ///
    /// # Errors
    /// Rejects foreign magic/version, reserved flags and truncation.
    pub fn read_header(&mut self, magic: [u8; 4], allowed: u16) -> Result<u16, BlobError> {
        let found = self.read_u32()?;
        if found != u32::from_le_bytes(magic) {
            return Err(BlobError::Version { found, expected: 1 });
        }
        let version = self.read_u16()?;
        if version != 1 {
            return Err(BlobError::Version {
                found: u32::from(version),
                expected: 1,
            });
        }
        let flags = self.read_u16()?;
        if flags & !allowed != 0 {
            return Err(BlobError::Corrupt);
        }
        Ok(flags)
    }

    /// # Errors
    ///
    /// Errors if fewer than eight bytes are left.
    pub fn read_u64(&mut self) -> Result<u64, BlobError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    /// # Errors
    ///
    /// Errors if no byte is left.
    pub fn read_u8(&mut self) -> Result<u8, BlobError> {
        let value = self
            .bytes
            .get(self.cursor)
            .copied()
            .ok_or(BlobError::Corrupt)?;
        self.cursor += 1;
        Ok(value)
    }

    /// Bytes not yet consumed.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.bytes.len() - self.cursor
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::Reader;
    use crate::Writer;

    #[kithara::test]
    fn varints_are_canonical_and_refuse_overflow_and_truncation() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[0]),
            (127, &[0x7f]),
            (128, &[0x80, 1]),
            (16_384, &[0x80, 0x80, 1]),
            (
                u64::MAX,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
            ),
        ];
        for &(value, expected) in cases {
            let mut bytes = Vec::new();
            Writer::new(&mut bytes).write_varint(value);
            assert_eq!(bytes.as_slice(), expected);
            let mut reader = Reader::new(&bytes);
            assert_eq!(reader.read_varint().unwrap(), value);
            reader.finish().unwrap();
            for cut in 0..bytes.len() {
                assert!(Reader::new(&bytes[..cut]).read_varint().is_err());
            }
        }
        let invalid: &[&[u8]] = &[
            &[0x80, 0],
            &[0x81, 0],
            &[0x80; 10],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 2],
        ];
        for bytes in invalid {
            assert!(Reader::new(bytes).read_varint().is_err());
        }
    }
}
