use super::{
    AudioConverter, AudioToolboxError, audio_format_get_property, audio_format_get_property_info,
    sys::{
        AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT, NO_ERR, audio_converter_get_property,
        audio_converter_get_property_info,
    },
};

impl AudioConverter {
    fn expand_output_layout(&mut self, channels: u16) -> Result<bool, AudioToolboxError> {
        let tag = self.layout_buffer[0];
        if tag != 0 && tag != 0x10000 && tag & 0xffff != u32::from(channels) {
            return Err(invalid_layout());
        }
        if tag >> 16 == 0xffff {
            return Ok(false);
        }
        if tag != 0 {
            let (property, specifier) = if tag == 0x10000 {
                (u32::from_be_bytes(*b"cmpb"), self.layout_buffer[1])
            } else {
                (u32::from_be_bytes(*b"cmpl"), tag)
            };
            let size = audio_format_get_property_info(property, &specifier).map_err(|status| {
                AudioToolboxError::status("ChannelLayoutForTag/Bitmap", status)
            })?;
            self.layout_buffer.resize(
                usize::try_from(size)
                    .map_err(|_| invalid_layout())?
                    .div_ceil(4),
                0,
            );
            let written =
                audio_format_get_property(property, &specifier, &mut self.layout_buffer, size)
                    .map_err(|status| {
                        AudioToolboxError::status("ChannelLayoutForTag/Bitmap", status)
                    })?;
            if written != size {
                return Err(invalid_layout());
            }
        }
        Ok(true)
    }

    /// Reads the negotiated PCM output labels in native sample order.
    /// `None` denotes an unsupported property, an empty property, or an explicit unknown tag.
    /// Storage belongs to the converter and is reused across output queries.
    ///
    /// # Errors
    /// Returns native query errors or a malformed layout/count declaration.
    pub fn output_channel_labels(
        &mut self,
        channels: u16,
    ) -> Result<Option<&[u32]>, AudioToolboxError> {
        if channels == 0 {
            return Err(invalid_layout());
        }
        if !self.read_output_layout()? {
            self.layout_raw.clear();
            self.layout_scratch.clear();
            return Ok(None);
        }
        if self.layout_buffer != self.layout_raw
            || self.layout_scratch.len() != usize::from(channels)
        {
            self.layout_raw.clone_from(&self.layout_buffer);
            self.layout_scratch.clear();
            if !self.expand_output_layout(channels)? {
                return Ok(None);
            }
            read_labels(&self.layout_buffer, channels, &mut self.layout_scratch)?;
        }
        Ok(Some(&self.layout_scratch))
    }

    fn read_output_layout(&mut self) -> Result<bool, AudioToolboxError> {
        let mut size = 0;
        let mut writable = 0_u8;
        // SAFETY: this live converter owns the property; both out parameters are writable.
        let status = unsafe {
            audio_converter_get_property_info(
                self.as_raw(),
                AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT,
                &mut size,
                &mut writable,
            )
        };
        // Unannotated PCM has no layout property: AudioFormat reports unknown format with no payload.
        if status == i32::from_be_bytes(*b"prop")
            || (status == i32::from_be_bytes(*b"fmt?") && size == 0)
            || (status == NO_ERR && size == 0)
        {
            return Ok(false);
        }
        check_status(status)?;
        self.layout_buffer.resize(
            usize::try_from(size)
                .map_err(|_| invalid_layout())?
                .div_ceil(4),
            0,
        );
        // SAFETY: the aligned buffer covers the size returned by this converter's property query.
        let status = unsafe {
            audio_converter_get_property(
                self.as_raw(),
                AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT,
                &mut size,
                self.layout_buffer.as_mut_ptr().cast(),
            )
        };
        check_status(status)?;
        let bytes = usize::try_from(size).map_err(|_| invalid_layout())?;
        if bytes < 12 || !bytes.is_multiple_of(4) || bytes > self.layout_buffer.len() * 4 {
            return Err(invalid_layout());
        }
        self.layout_buffer.truncate(bytes / 4);
        Ok(true)
    }

    /// Reorders the current output using (label, current output index) assignments.
    /// Both the native channel map and its output declaration are updated.
    ///
    /// # Errors
    /// Returns malformed permutation or native configuration/query errors.
    pub fn set_output_channel_order(
        &mut self,
        channels: &[(u32, usize)],
    ) -> Result<(), AudioToolboxError> {
        self.layout_raw.clear();
        let count = u32::try_from(channels.len()).map_err(|_| invalid_layout())?;
        let mut size = count.checked_mul(4).ok_or_else(invalid_layout)?;
        self.layout_buffer.resize(channels.len(), 0);
        // SAFETY: the aligned buffer covers exactly count channel-map entries.
        let status = unsafe {
            audio_converter_get_property(
                self.as_raw(),
                u32::from_be_bytes(*b"chmp"),
                &mut size,
                self.layout_buffer.as_mut_ptr().cast(),
            )
        };
        check_status(status)?;
        if size != count * 4 {
            return Err(invalid_layout());
        }
        self.layout_scratch.clear();
        for (index, (_, native)) in channels.iter().enumerate() {
            if channels[..index]
                .iter()
                .any(|(_, previous)| previous == native)
            {
                return Err(invalid_layout());
            }
            self.layout_scratch
                .push(*self.layout_buffer.get(*native).ok_or_else(invalid_layout)?);
        }
        self.layout_buffer.clear();
        self.layout_buffer.extend_from_slice(&[0, 0, count]);
        for (label, _) in channels {
            self.layout_buffer.extend_from_slice(&[*label, 0, 0, 0, 0]);
        }
        let bytes = u32::try_from(self.layout_buffer.len() * 4).map_err(|_| invalid_layout())?;
        // SAFETY: the initialized buffer contains the complete variable-sized AudioChannelLayout.
        let status = unsafe {
            super::sys::audio_converter_set_property(
                self.as_raw(),
                AUDIO_CONVERTER_OUTPUT_CHANNEL_LAYOUT,
                bytes,
                self.layout_buffer.as_ptr().cast(),
            )
        };
        check_status(status)?;
        // SAFETY: mapping is a validated permutation of the native map with count initialized entries.
        let status = unsafe {
            super::sys::audio_converter_set_property(
                self.as_raw(),
                u32::from_be_bytes(*b"chmp"),
                count * 4,
                self.layout_scratch.as_ptr().cast(),
            )
        };
        check_status(status)
    }
}

fn read_labels(
    data: &[u32],
    channels: u16,
    labels: &mut Vec<u32>,
) -> Result<(), AudioToolboxError> {
    let count = data.get(2).copied().ok_or_else(invalid_layout)?;
    if count != u32::from(channels) || data.len() < 3 + usize::from(channels) * 5 {
        return Err(invalid_layout());
    }
    labels.clear();
    for description in data[3..]
        .as_chunks::<5>()
        .0
        .iter()
        .take(usize::from(channels))
    {
        let label = description[0];
        // Unknown/unused/coordinate labels can repeat; positioned labels cannot.
        if label != 0 && label != u32::MAX && label != 100 && labels.contains(&label) {
            return Err(invalid_layout());
        }
        labels.push(label);
    }
    Ok(())
}

const fn invalid_layout() -> AudioToolboxError {
    AudioToolboxError::InvalidChannelLayout
}

fn check_status(status: i32) -> Result<(), AudioToolboxError> {
    if status == NO_ERR {
        Ok(())
    } else {
        Err(AudioToolboxError::status(
            "AudioConverter channel layout",
            status,
        ))
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(platform = apple)]
    fn channel_layout_rejects_malformed_declarations() {
        for data in [
            vec![],
            vec![0, 0, 2],
            vec![0, 0, 1, 1, 0, 0, 0, 0],
            vec![0, 0, 2, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0],
        ] {
            assert!(matches!(
                read_labels(&data, 2, &mut Vec::new()),
                Err(AudioToolboxError::InvalidChannelLayout)
            ));
        }
    }
}
