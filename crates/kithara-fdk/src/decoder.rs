use std::ptr::NonNull;

use fdk_aac_sys as sys;

use crate::StreamInfo;

/// Failure to configure, feed, or execute the native decoder.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The native decoder could not allocate its instance.
    #[error("FDK AAC decoder allocation failed")]
    AllocationFailed,
    /// The decoder did not expose its stream information.
    #[error("FDK AAC stream information is missing")]
    MissingStreamInfo,
    /// Native output did not expose a valid channel map.
    #[error("FDK AAC output channel map is missing")]
    MissingChannelMap,
    /// An input length or output capacity exceeds the native API range.
    #[error("FDK AAC buffer length exceeds the native API range")]
    LengthOverflow,
    /// The decoder did not consume the complete input packet.
    #[error("FDK AAC decoder did not accept the complete packet")]
    IncompleteInput,
    /// The native decoder reported a failed operation.
    #[error("FDK AAC decoder operation failed with status {0:#x}")]
    NativeStatus(u32),
}

/// Exclusively owned FDK AAC decoder configured for raw MPEG-4 packets.
pub struct Decoder {
    handle: NonNull<sys::AAC_DECODER_INSTANCE>,
}

// SAFETY: this instance exclusively owns the handle; moving it transfers all decoder state.
unsafe impl Send for Decoder {}
// SAFETY: shared methods only read stream metadata. Every native mutation requires &mut self.
unsafe impl Sync for Decoder {}

impl Decoder {
    /// Creates a decoder from MPEG-4 `AudioSpecificConfig` bytes.
    ///
    /// # Errors
    /// Returns an error if allocation fails, the configuration is too large, or FDK rejects it.
    pub fn new(extra: &[u8]) -> Result<Self, Error> {
        // SAFETY: the raw transport has one layer and returns a fresh exclusively owned handle.
        let handle = unsafe { sys::aacDecoder_Open(sys::TRANSPORT_TYPE_TT_MP4_RAW, 1) };
        let decoder = Self {
            handle: NonNull::new(handle).ok_or(Error::AllocationFailed)?,
        };
        let mut bytes = extra.as_ptr().cast_mut();
        let length = u32::try_from(extra.len()).map_err(|_| Error::LengthOverflow)?;
        // SAFETY: the handle is live and ConfigRaw reads the supplied initialized configuration.
        check(unsafe { sys::aacDecoder_ConfigRaw(decoder.handle.as_ptr(), &mut bytes, &length) })?;
        Ok(decoder)
    }

    /// Reads channel types and sub-indices for the actual interleaved output buffer.
    ///
    /// # Errors
    /// Returns an error if native output metadata is absent or invalid.
    pub fn output_channels(
        &self,
    ) -> Result<impl ExactSizeIterator<Item = (u32, u8)> + Clone + '_, Error> {
        let info = self.stream_info()?;
        let count = usize::try_from(info.numChannels).map_err(|_| Error::MissingChannelMap)?;
        if count == 0 || info.pChannelType.is_null() || info.pChannelIndices.is_null() {
            return Err(Error::MissingChannelMap);
        }
        // SAFETY: FDK owns both arrays with numChannels entries until the next mutable decoder call.
        let types = unsafe { std::slice::from_raw_parts(info.pChannelType, count) };
        // SAFETY: the same native lifetime and length contract applies to channel sub-indices.
        let indices = unsafe { std::slice::from_raw_parts(info.pChannelIndices, count) };
        Ok(types.iter().copied().zip(indices.iter().copied()))
    }

    /// Decodes one frame, or flushes delayed native PCM when `draining` is true.
    ///
    /// # Errors
    /// Returns an error if the output capacity is too large or FDK fails to decode a frame.
    pub fn decode_frame(&mut self, pcm: &mut [i16], draining: bool) -> Result<(), Error> {
        let length = i32::try_from(pcm.len()).map_err(|_| Error::LengthOverflow)?;
        let flags = if draining { sys::AACDEC_FLUSH } else { 0 };
        // SAFETY: pcm has length writable i16 elements; this handle is exclusively borrowed.
        let status = unsafe {
            sys::aacDecoder_DecodeFrame(self.handle.as_ptr(), pcm.as_mut_ptr(), length, flags)
        };
        check(status)
    }

    /// Supplies one complete raw AAC packet to the native decoder.
    ///
    /// # Errors
    /// Returns an error if the packet is too large or FDK cannot consume it completely.
    pub fn fill(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let mut input = bytes.as_ptr().cast_mut();
        let length = u32::try_from(bytes.len()).map_err(|_| Error::LengthOverflow)?;
        let mut valid = length;
        // SAFETY: Fill reads one initialized packet, updates valid, and does not retain its pointer.
        check(unsafe {
            sys::aacDecoder_Fill(self.handle.as_ptr(), &mut input, &length, &mut valid)
        })?;
        if valid != 0 {
            return Err(Error::IncompleteInput);
        }
        Ok(())
    }

    /// Borrows the native stream metadata until the next decoder mutation.
    ///
    /// # Errors
    /// Returns an error if the native decoder has no stream metadata.
    pub fn stream_info(&self) -> Result<&StreamInfo, Error> {
        // SAFETY: the handle is live; GetStreamInfo returns metadata owned by this decoder.
        let info = unsafe { sys::aacDecoder_GetStreamInfo(self.handle.as_ptr()).as_ref() };
        info.ok_or(Error::MissingStreamInfo)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: this owner closes its fresh handle exactly once, after all borrows have ended.
        unsafe { sys::aacDecoder_Close(self.handle.as_ptr()) };
    }
}

fn check(status: sys::AAC_DECODER_ERROR) -> Result<(), Error> {
    if status == sys::AAC_DECODER_ERROR_AAC_DEC_OK {
        Ok(())
    } else {
        Err(Error::NativeStatus(status))
    }
}

#[cfg(test)]
mod layout_tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn channel_layout_cfg7_native_wave_slots() {
        let mut decoder = Decoder::new(&[0x11, 0xb8]).unwrap();
        // SAFETY: this test exclusively owns the live handle; zero selects native channel count.
        check(unsafe {
            sys::aacDecoder_SetParam(
                decoder.handle.as_ptr(),
                sys::AACDEC_PARAM_AAC_PCM_MAX_OUTPUT_CHANNELS,
                0,
            )
        })
        .unwrap();
        let mut bytes = include_bytes!("../tests/fixtures/layout-8-wide.aac").as_slice();
        let mut pcm = [0i16; 8192];
        let mut samples = Vec::new();
        while !bytes.is_empty() {
            let len = (usize::from(bytes[3] & 3) << 11)
                | (usize::from(bytes[4]) << 3)
                | usize::from(bytes[5] >> 5);
            decoder.fill(&bytes[7..len]).unwrap();
            decoder.decode_frame(&mut pcm, false).unwrap();
            assert_eq!(decoder.stream_info().unwrap().numChannels, 8);
            assert_eq!(
                decoder.output_channels().unwrap().collect::<Vec<_>>(),
                [
                    (1, 3),
                    (1, 4),
                    (1, 0),
                    (4, 0),
                    (3, 0),
                    (3, 1),
                    (1, 1),
                    (1, 2)
                ]
            );
            let frames = usize::try_from(decoder.stream_info().unwrap().frameSize).unwrap();
            samples.extend_from_slice(&pcm[..frames * 8]);
            bytes = &bytes[len..];
        }
        for (channel, frequency) in [160usize, 240, 320, 80, 400, 480, 560, 640]
            .into_iter()
            .enumerate()
        {
            let plane: Vec<_> = samples
                .as_chunks::<8>()
                .0
                .iter()
                .skip(4096)
                .take(12000)
                .map(|frame| frame[channel])
                .collect();
            assert_eq!(plane.len(), 12000);
            let crossings = plane
                .windows(2)
                .filter(|pair| pair[0] <= 0 && pair[1] > 0)
                .count();
            assert!(
                crossings.abs_diff(frequency / 4) <= 1,
                "channel {channel}: {crossings}"
            );
        }
    }
}
