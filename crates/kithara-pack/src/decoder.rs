use std::ops::Range;

use sha2::{Digest, Sha256};
use tar::Header;

use crate::{Directory, Entry, Error, Limits, PackPin, format::Index};

/// A staged entry description or a borrowed slice of its payload.
#[derive(Debug)]
pub enum Event<'a> {
    /// Begin an entry; empty entries have no subsequent data events.
    Entry(Entry),
    /// Sequential data within the most recently announced entry.
    Data { offset: u64, bytes: &'a [u8] },
}

/// Incremental USTAR framing with one 512-byte header and bounded path metadata.
///
/// Payload events borrow the caller's input. Nothing is admitted until `finish`
/// checks the caller's immutable archive pin. Dropping this owner cancels it.
pub struct Decoder {
    index: Index<Range<u64>>,
    pin: PackPin,
    hash: Sha256,
    header: [u8; 512],
    failed: bool,
    offset: u64,
    received: u64,
    remaining: u64,
    zeros: u8,
    header_used: usize,
    padding: usize,
}

impl Decoder {
    /// Start a transfer with a trusted identity and application-owned limits.
    ///
    /// # Errors
    /// Refuses pins that cannot fit the supported framing or resource limits.
    pub fn new(pin: PackPin, limits: Limits) -> Result<Self, Error> {
        let overhead = u64::try_from(limits.entries)
            .map_err(|_| Error::Limit)?
            .checked_mul(1023)
            .and_then(|n| n.checked_add(1024))
            .ok_or(Error::Limit)?;
        let max_bytes = limits
            .payload_bytes
            .checked_add(overhead)
            .ok_or(Error::Limit)?;
        if pin.byte_length < 1024 || !pin.byte_length.is_multiple_of(512) {
            return Err(Error::Invalid("invalid pinned archive length"));
        }
        if pin.byte_length > max_bytes {
            return Err(Error::Limit);
        }
        Ok(Self {
            pin,
            index: Index::new(limits),
            header: [0; 512],
            header_used: 0,
            remaining: 0,
            offset: 0,
            padding: 0,
            zeros: 0,
            failed: false,
            received: 0,
            hash: Sha256::new(),
        })
    }

    fn consume<'a>(&mut self, input: &mut &'a [u8], count: usize) -> Result<&'a [u8], Error> {
        let (bytes, rest) = input.split_at(count);
        let received = self
            .received
            .checked_add(count as u64)
            .ok_or(Error::Limit)?;
        if received > self.pin.byte_length {
            return Err(Error::Limit);
        }
        self.received = received;
        self.hash.update(bytes);
        *input = rest;
        Ok(bytes)
    }

    fn entry(&mut self) -> Result<Entry, Error> {
        let header = Header::from_byte_slice(&self.header);
        let checksum: u32 = self
            .header
            .iter()
            .enumerate()
            .map(|(index, &byte)| {
                if (148..156).contains(&index) {
                    32
                } else {
                    u32::from(byte)
                }
            })
            .sum();
        if header.cksum()? != checksum
            || header.as_ustar().is_none()
            || !header.entry_type().is_file()
            || header.link_name_bytes().is_some()
        {
            return Err(Error::Invalid("unsupported or corrupt USTAR header"));
        }
        let path = String::from_utf8(header.path_bytes().into_owned())
            .map_err(|_| Error::Invalid("non-UTF-8 path"))?;
        let size = header.size()?;
        let end = self.received.checked_add(size).ok_or(Error::Limit)?;
        if end > self.pin.byte_length - 1024 {
            return Err(Error::Limit);
        }
        let range = self.received..end;
        self.index.insert(path.clone(), size, range.clone())?;
        self.remaining = size;
        self.offset = 0;
        self.padding = ((512 - size % 512) % 512) as usize;
        Ok(Entry { range, path })
    }

    /// Check framing, exact length and SHA-256 before publishing staged resources.
    ///
    /// # Errors
    /// Refuses failed, incomplete, truncated or incorrectly pinned transfers.
    pub fn finish(self) -> Result<Directory, Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        if self.zeros != 2 || self.header_used != 0 {
            return Err(Error::Invalid("incomplete archive"));
        }
        Self::verify(self.hash, self.received, self.pin)?;
        Ok(Directory::new(self.index.into(), self.pin))
    }

    fn verify(hash: Sha256, received: u64, pin: PackPin) -> Result<(), Error> {
        if received != pin.byte_length
            || <[u8; 32]>::from(hash.finalize()) != pin.sha256
        {
            return Err(Error::Integrity);
        }
        Ok(())
    }

    // A caller limit can stop parsing a valid cache entry. Finish its digest before eviction.
    #[cfg(feature = "runtime")]
    pub(crate) fn cached_chunk(&mut self, mut input: &[u8]) -> Result<(), Error> {
        while !self.failed && !input.is_empty() {
            match self.next(&mut input) {
                Ok(_) | Err(Error::Limit) => {}
                Err(error) => return Err(error),
            }
        }
        let count = input.len();
        if count != 0 {
            self.consume(&mut input, count)?;
        }
        Ok(())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn finish_cached(self) -> Result<Directory, Error> {
        if self.failed {
            Self::verify(self.hash, self.received, self.pin)?;
            return Err(Error::Limit);
        }
        self.finish()
    }

    /// Consume input through the next entry/data event, or until input is empty.
    ///
    /// # Errors
    /// Invalid framing, names, kinds, padding or caller limits poison the transfer.
    pub fn next<'a>(&mut self, input: &mut &'a [u8]) -> Result<Option<Event<'a>>, Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        let result = self.read(input);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn read<'a>(&mut self, input: &mut &'a [u8]) -> Result<Option<Event<'a>>, Error> {
        while !input.is_empty() {
            if self.zeros == 2 {
                return Err(Error::Invalid("trailing bytes"));
            }
            if self.remaining != 0 {
                let count = usize::try_from(self.remaining.min(input.len() as u64))
                    .map_err(|_| Error::Limit)?;
                let offset = self.offset;
                let bytes = self.consume(input, count)?;
                self.remaining -= count as u64;
                self.offset += count as u64;
                return Ok(Some(Event::Data { offset, bytes }));
            }
            if self.padding != 0 {
                let count = self.padding.min(input.len());
                if self.consume(input, count)?.iter().any(|&byte| byte != 0) {
                    return Err(Error::Invalid("nonzero padding"));
                }
                self.padding -= count;
                continue;
            }
            if let Some(entry) = self.read_header(input)? {
                return Ok(Some(Event::Entry(entry)));
            }
        }
        Ok(None)
    }

    fn read_header(&mut self, input: &mut &[u8]) -> Result<Option<Entry>, Error> {
        let count = (512 - self.header_used).min(input.len());
        let bytes = self.consume(input, count)?;
        self.header[self.header_used..self.header_used + count].copy_from_slice(bytes);
        self.header_used += count;
        if self.header_used < 512 {
            return Ok(None);
        }
        self.header_used = 0;
        if self.header.iter().all(|&byte| byte == 0) {
            self.zeros += 1;
            return Ok(None);
        }
        if self.zeros != 0 {
            return Err(Error::Invalid("entry after end marker"));
        }
        self.entry().map(Some)
    }
}
