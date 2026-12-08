use std::{
    ffi::c_void,
    mem::size_of,
    ptr::{self, NonNull},
};

use super::{
    buffer::{AudioBufferListTarget, AudioBufferListWriter},
    error::AudioToolboxError,
    pod::ApplePod,
    sys::{
        AUDIO_CONVERTER_ERR_NO_DATA_NOW, AudioBufferList, AudioConverterRef,
        AudioStreamBasicDescription, AudioStreamPacketDescription, NO_ERR, OSStatus, PARAM_ERR,
        UInt32, audio_converter_dispose, audio_converter_fill_complex_buffer,
        audio_converter_get_property, audio_converter_new, audio_converter_reset,
        audio_converter_set_property,
    },
};

pub trait AudioConverterInput {
    fn fill(&mut self, request: AudioConverterInputRequest<'_>) -> OSStatus;
}

pub struct AudioConverterInputRequest<'a> {
    pub packets: &'a mut UInt32,
    pub buffers: AudioBufferListWriter<'a>,
    pub packet_descriptions: PacketDescriptionsOut<'a>,
}

pub struct PacketDescriptionsOut<'a> {
    ptr: Option<&'a mut *mut AudioStreamPacketDescription>,
}

impl PacketDescriptionsOut<'_> {
    pub fn clear(&mut self) {
        if let Some(ptr) = self.ptr.as_deref_mut() {
            *ptr = ptr::null_mut();
        }
    }

    pub fn set_one(&mut self, description: &mut AudioStreamPacketDescription) {
        if let Some(ptr) = self.ptr.as_deref_mut() {
            *ptr = ptr::from_mut(description);
        }
    }
}

pub struct AudioConverterPacketInput {
    format: AudioStreamBasicDescription,
    packet_ptr: *const u8,
    packet_desc: AudioStreamPacketDescription,
    packet_len: UInt32,
    reached_eof: bool,
}

// SAFETY: the raw pointer is a borrowed packet slice consumed synchronously.
// SAFETY: the wrapper is not Sync, and callers clear it before moving work.
unsafe impl Send for AudioConverterPacketInput {}

impl AudioConverterPacketInput {
    /// Creates an input cursor using the converter's source packet format.
    #[must_use]
    pub const fn new(format: AudioStreamBasicDescription) -> Self {
        Self {
            format,
            packet_ptr: ptr::null(),
            packet_desc: AudioStreamPacketDescription {
                start_offset: 0,
                variable_frames_in_packet: 0,
                data_byte_size: 0,
            },
            packet_len: 0,
            reached_eof: false,
        }
    }

    pub const fn clear(&mut self) {
        self.packet_ptr = ptr::null();
        self.packet_len = 0;
        self.reached_eof = false;
    }

    pub const fn finish(&mut self) {
        self.packet_ptr = ptr::null();
        self.packet_len = 0;
        self.reached_eof = true;
    }

    pub fn set(&mut self, data: &[u8], description: AudioStreamPacketDescription) -> OSStatus {
        let Ok(len) = UInt32::try_from(data.len()) else {
            return PARAM_ERR;
        };
        if self.format.channels_per_frame == 0
            || (self.format.bytes_per_packet != 0
                && !len.is_multiple_of(self.format.bytes_per_packet))
        {
            return PARAM_ERR;
        }
        self.packet_ptr = data.as_ptr();
        self.packet_len = len;
        self.packet_desc = AudioStreamPacketDescription {
            start_offset: 0,
            variable_frames_in_packet: description.variable_frames_in_packet,
            data_byte_size: len,
        };
        self.reached_eof = false;
        NO_ERR
    }
}

impl AudioConverterInput for AudioConverterPacketInput {
    fn fill(&mut self, mut request: AudioConverterInputRequest<'_>) -> OSStatus {
        if self.packet_len == 0 {
            *request.packets = 0;
            return if self.reached_eof {
                NO_ERR
            } else {
                AUDIO_CONVERTER_ERR_NO_DATA_NOW
            };
        }

        let (packets, bytes, variable_packet) = if let Some(available_packets) =
            self.packet_len.checked_div(self.format.bytes_per_packet)
        {
            let packets = available_packets.min(*request.packets);
            (packets, self.format.bytes_per_packet * packets, false)
        } else {
            let packets = 1.min(*request.packets);
            (packets, self.packet_len * packets, true)
        };
        let status = set_packet_buffer(
            &mut request.buffers,
            self.format.channels_per_frame,
            bytes,
            self.packet_ptr,
        );
        if status != NO_ERR {
            return status;
        }
        *request.packets = packets;
        if variable_packet && packets != 0 {
            request.packet_descriptions.set_one(&mut self.packet_desc);
        } else {
            request.packet_descriptions.clear();
        }
        self.packet_ptr = self.packet_ptr.wrapping_add(bytes as usize);
        self.packet_len -= bytes;
        NO_ERR
    }
}

pub struct AudioConverter {
    raw: NonNull<c_void>,
    pub(super) layout_buffer: Vec<u32>,
    pub(super) layout_raw: Vec<u32>,
    pub(super) layout_scratch: Vec<u32>,
}

// SAFETY: AudioConverterRef is an opaque Core Audio handle.
// SAFETY: the safe wrapper exposes mutable methods only, and it is not Sync.
unsafe impl Send for AudioConverter {}

impl AudioConverter {
    /// Creates an `AudioToolbox` converter for the two stream formats.
    ///
    /// # Errors
    ///
    /// Returns an `AudioToolbox` error when the converter cannot be created.
    pub fn new(
        source_format: &AudioStreamBasicDescription,
        destination_format: &AudioStreamBasicDescription,
    ) -> Result<Self, AudioToolboxError> {
        let mut converter: AudioConverterRef = ptr::null_mut();
        // SAFETY: source/destination point at valid ASBD values.
        // SAFETY: converter is a writable out-param.
        let status =
            unsafe { audio_converter_new(source_format, destination_format, &mut converter) };
        if status != NO_ERR {
            return Err(AudioToolboxError::status("AudioConverterNew", status));
        }
        let raw = NonNull::new(converter)
            .ok_or_else(|| AudioToolboxError::config("AudioConverterNew returned null"))?;
        Ok(Self {
            raw,
            layout_buffer: Vec::new(),
            layout_raw: Vec::new(),
            layout_scratch: Vec::new(),
        })
    }

    #[must_use]
    pub const fn as_raw(&self) -> AudioConverterRef {
        self.raw.as_ptr()
    }

    pub fn fill_complex_buffer<I, O>(
        &mut self,
        input: &mut I,
        input_buffers: usize,
        output_packets: &mut UInt32,
        output: &mut O,
    ) -> OSStatus
    where
        I: AudioConverterInput,
        O: AudioBufferListTarget,
    {
        let mut bridge = InputBridge {
            input,
            input_buffers,
        };
        // SAFETY: self.raw is live and bridge is stack-pinned for the call.
        // SAFETY: output points at a live AudioBufferList target.
        unsafe {
            audio_converter_fill_complex_buffer(
                self.as_raw(),
                input_trampoline::<I>,
                ptr::from_mut(&mut bridge).cast::<c_void>(),
                output_packets,
                output.as_audio_buffer_list_mut_ptr(),
                ptr::null_mut(),
            )
        }
    }

    #[must_use]
    pub fn get_property<T>(&self, property: UInt32) -> Option<T>
    where
        T: ApplePod,
    {
        let mut value = T::default();
        let Ok(mut size) = UInt32::try_from(size_of::<T>()) else {
            return None;
        };
        // SAFETY: value is writable storage for exactly size bytes.
        let status = unsafe {
            audio_converter_get_property(
                self.as_raw(),
                property,
                &mut size,
                ptr::from_mut(&mut value).cast::<c_void>(),
            )
        };
        (status == NO_ERR).then_some(value)
    }

    pub fn reset(&mut self) -> OSStatus {
        // SAFETY: self.raw is a live converter handle.
        unsafe { audio_converter_reset(self.as_raw()) }
    }

    pub fn set_property_bytes(&mut self, property: UInt32, data: &[u8]) -> OSStatus {
        let Ok(size) = UInt32::try_from(data.len()) else {
            return PARAM_ERR;
        };
        // SAFETY: self.raw is a live converter handle; data points at size bytes.
        unsafe { audio_converter_set_property(self.as_raw(), property, size, data.as_ptr().cast()) }
    }
}

impl Drop for AudioConverter {
    fn drop(&mut self) {
        // SAFETY: raw was returned by audio_converter_new and is disposed once.
        let _ = unsafe { audio_converter_dispose(self.as_raw()) };
    }
}

struct InputBridge<'a, I> {
    input: &'a mut I,
    input_buffers: usize,
}

extern "C" fn input_trampoline<I>(
    _converter: AudioConverterRef,
    io_num_packets: *mut UInt32,
    io_data: *mut AudioBufferList,
    out_packet_desc: *mut *mut AudioStreamPacketDescription,
    user_data: *mut c_void,
) -> OSStatus
where
    I: AudioConverterInput,
{
    if io_num_packets.is_null() || io_data.is_null() || user_data.is_null() {
        return PARAM_ERR;
    }

    // SAFETY: user_data is the InputBridge pointer supplied by fill_complex_buffer.
    let bridge = unsafe { &mut *(user_data as *mut InputBridge<'_, I>) };
    // SAFETY: pointer was checked non-null and remains valid for this callback.
    let packets = unsafe { &mut *io_num_packets };
    // SAFETY: io_data was checked non-null above.
    let ptr = unsafe { NonNull::new_unchecked(io_data) };
    let buffers = AudioBufferListWriter {
        ptr,
        capacity: bridge.input_buffers,
        _marker: std::marker::PhantomData,
    };
    let packet_descriptions = if out_packet_desc.is_null() {
        PacketDescriptionsOut { ptr: None }
    } else {
        // SAFETY: non-null out-param from AudioConverter.
        let out_packet_desc = unsafe { &mut *out_packet_desc };
        PacketDescriptionsOut {
            ptr: Some(out_packet_desc),
        }
    };

    bridge.input.fill(AudioConverterInputRequest {
        packets,
        buffers,
        packet_descriptions,
    })
}

fn set_packet_buffer(
    buffers: &mut AudioBufferListWriter<'_>,
    channels: UInt32,
    packet_len: UInt32,
    packet_ptr: *const u8,
) -> OSStatus {
    if buffers.set_number_buffers(1).is_err() {
        return PARAM_ERR;
    }
    buffers.set_raw_buffer(0, channels, packet_len, packet_ptr.cast_mut().cast());
    NO_ERR
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::audio_toolbox::{
        AUDIO_FORMAT_FLAGS_NATIVE_FLOAT_PACKED, AUDIO_FORMAT_LINEAR_PCM, AUDIO_FORMAT_MPEG4_AAC,
        AudioBuffer, OwnedAudioBufferList,
    };

    fn pcm_format(channels: u32) -> AudioStreamBasicDescription {
        AudioStreamBasicDescription {
            sample_rate: 44_100.0,
            format_id: AUDIO_FORMAT_LINEAR_PCM,
            format_flags: AUDIO_FORMAT_FLAGS_NATIVE_FLOAT_PACKED,
            bytes_per_packet: channels * 4,
            frames_per_packet: 1,
            bytes_per_frame: channels * 4,
            channels_per_frame: channels,
            bits_per_channel: 32,
            ..Default::default()
        }
    }

    fn fill_request(
        input: &mut AudioConverterPacketInput,
        buffers: &mut OwnedAudioBufferList,
        requested: u32,
        descriptions: &mut *mut AudioStreamPacketDescription,
    ) -> (OSStatus, u32) {
        let mut packets = requested;
        let status = input.fill(AudioConverterInputRequest {
            packets: &mut packets,
            buffers: buffers.writer(),
            packet_descriptions: PacketDescriptionsOut {
                ptr: Some(descriptions),
            },
        });
        (status, packets)
    }

    fn first_buffer(buffers: &mut OwnedAudioBufferList) -> AudioBuffer {
        // SAFETY: the owned list was allocated for one initialized buffer.
        unsafe { (*buffers.as_audio_buffer_list_mut_ptr()).buffers[0] }
    }

    struct ObservedInput {
        input: AudioConverterPacketInput,
        packets: Vec<u32>,
    }

    impl AudioConverterInput for ObservedInput {
        fn fill(&mut self, request: AudioConverterInputRequest<'_>) -> OSStatus {
            let AudioConverterInputRequest {
                packets,
                buffers,
                packet_descriptions,
            } = request;
            let status = self.input.fill(AudioConverterInputRequest {
                packets: &mut *packets,
                buffers,
                packet_descriptions,
            });
            if *packets > 0 {
                self.packets.push(*packets);
            }
            status
        }
    }

    #[kithara::test(platform = apple)]
    #[case::mono(1)]
    #[case::stereo(2)]
    fn pcm_blocks_report_one_packet_per_frame(#[case] channels: u32) {
        let format = pcm_format(channels);
        let samples = 4096 * usize::try_from(channels).expect("test channel count");
        let input: Vec<u8> = vec![0.25f32; samples]
            .into_iter()
            .flat_map(f32::to_ne_bytes)
            .collect();
        let mut observed = ObservedInput {
            input: AudioConverterPacketInput::new(format),
            packets: Vec::new(),
        };
        assert_eq!(
            observed
                .input
                .set(&input, AudioStreamPacketDescription::default()),
            NO_ERR
        );
        let mut output_samples = vec![0.0f32; samples];
        let mut output = OwnedAudioBufferList::new(1).expect("one interleaved buffer");
        output.writer().set_raw_buffer(
            0,
            channels,
            u32::try_from(input.len()).expect("test byte count"),
            output_samples.as_mut_ptr().cast(),
        );
        let mut converter = AudioConverter::new(&format, &format).expect("valid PCM formats");
        let mut frames = 4096;
        let status = converter.fill_complex_buffer(&mut observed, 1, &mut frames, &mut output);

        assert_eq!(observed.packets, vec![4096]);
        assert_eq!(status, NO_ERR);
        assert_eq!(frames, 4096);
        assert_eq!(output_samples, vec![0.25f32; samples]);
    }

    #[kithara::test(platform = apple)]
    fn fixed_packets_preserve_the_tail_between_limited_requests() {
        let data = [0u8; 32];
        let mut input = AudioConverterPacketInput::new(pcm_format(1));
        assert_eq!(
            input.set(&data, AudioStreamPacketDescription::default()),
            NO_ERR
        );
        let mut buffers = OwnedAudioBufferList::new(1).expect("one input buffer");
        let mut descriptions = ptr::dangling_mut();

        for (requested, expected, offset) in [(0, 0, 0), (3, 3, 0), (3, 3, 12), (8, 2, 24)] {
            assert_eq!(
                fill_request(&mut input, &mut buffers, requested, &mut descriptions),
                (NO_ERR, expected)
            );
            let buffer = first_buffer(&mut buffers);
            assert_eq!(buffer.number_channels, 1);
            assert_eq!(buffer.data_byte_size, expected * 4);
            assert_eq!(
                buffer.data.cast_const(),
                data.as_ptr().wrapping_add(offset).cast()
            );
            assert!(descriptions.is_null());
        }
        assert_eq!(
            fill_request(&mut input, &mut buffers, 1, &mut descriptions),
            (AUDIO_CONVERTER_ERR_NO_DATA_NOW, 0)
        );
        input.finish();
        assert_eq!(
            fill_request(&mut input, &mut buffers, 1, &mut descriptions),
            (NO_ERR, 0)
        );
    }

    #[kithara::test(platform = apple)]
    fn variable_packets_preserve_description_and_channel_count() {
        let data = [0u8; 32];
        let format = AudioStreamBasicDescription {
            sample_rate: 44_100.0,
            format_id: AUDIO_FORMAT_MPEG4_AAC,
            frames_per_packet: 1024,
            channels_per_frame: 2,
            ..Default::default()
        };
        let mut input = AudioConverterPacketInput::new(format);
        assert_eq!(
            input.set(
                &data,
                AudioStreamPacketDescription {
                    variable_frames_in_packet: 1024,
                    ..Default::default()
                }
            ),
            NO_ERR
        );
        let mut buffers = OwnedAudioBufferList::new(1).expect("one input buffer");
        let mut descriptions = ptr::null_mut();
        assert_eq!(
            fill_request(&mut input, &mut buffers, 8, &mut descriptions),
            (NO_ERR, 1)
        );
        let buffer = first_buffer(&mut buffers);
        assert_eq!(buffer.number_channels, 2);
        assert_eq!(buffer.data_byte_size, 32);
        assert!(!descriptions.is_null());
        // SAFETY: fill_request points at the live input's packet description.
        let description = unsafe { &*descriptions };
        assert_eq!(description.variable_frames_in_packet, 1024);
        assert_eq!(description.data_byte_size, 32);
    }

    #[kithara::test(platform = apple)]
    fn misaligned_pcm_input_does_not_replace_pending_data() {
        let data = [0u8; 4];
        let mut input = AudioConverterPacketInput::new(pcm_format(1));
        assert_eq!(
            input.set(&data, AudioStreamPacketDescription::default()),
            NO_ERR
        );
        assert_eq!(
            input.set(&[0; 5], AudioStreamPacketDescription::default()),
            PARAM_ERR
        );
        let mut buffers = OwnedAudioBufferList::new(1).expect("one input buffer");
        let mut descriptions = ptr::null_mut();
        assert_eq!(
            fill_request(&mut input, &mut buffers, 1, &mut descriptions),
            (NO_ERR, 1)
        );
        let buffer = first_buffer(&mut buffers);
        assert_eq!(buffer.data_byte_size, 4);
        assert_eq!(buffer.data.cast_const(), data.as_ptr().cast());
    }
}
