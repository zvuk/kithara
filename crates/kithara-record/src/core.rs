use kithara_encode::{
    CodecTiming, ContainerSession, ContainerWrite, EncoderSession, MixSidecarSpec,
    project_mix_sidecar,
};
use kithara_output::{RenderSink, RenderSinkError};

use crate::{RecordingConfig, RecordingError, RecordingResult, RecordingSink};

/// Shared encode, container, and transaction core for one recording part.
pub struct RecordingCore<S: RecordingSink> {
    container: Option<ContainerSession>,
    encoder: Option<EncoderSession>,
    expected_frames: Option<u64>,
    sink: Option<S>,
    frames: u64,
    channels: usize,
    sample_rate: u32,
}

impl<S: RecordingSink> RecordingCore<S> {
    /// Open one part and optionally preflight its exact frame count.
    ///
    /// # Errors
    /// Returns an encoding-profile or container-size failure. The supplied
    /// transaction is aborted before returning an error.
    pub fn new(
        config: &RecordingConfig,
        mut sink: S,
        expected_frames: Option<u64>,
    ) -> RecordingResult<Self, S::Error> {
        let encoder = match EncoderSession::new(config.encode()) {
            Ok(encoder) => encoder,
            Err(error) => {
                sink.abort();
                return Err(error.into());
            }
        };
        let container = match ContainerSession::new(config.encode()) {
            Ok(container) => container,
            Err(error) => {
                sink.abort();
                return Err(error.into());
            }
        };
        if let Some(frames) = expected_frames
            && let Err(error) = container.validate_frame_count(frames)
        {
            sink.abort();
            return Err(error.into());
        }

        Ok(Self {
            expected_frames,
            channels: usize::from(config.encode().channels),
            container: Some(container),
            encoder: Some(encoder),
            frames: 0,
            sample_rate: config.encode().sample_rate,
            sink: Some(sink),
        })
    }

    fn fail<T>(&mut self, error: RecordingError<S::Error>) -> RecordingResult<T, S::Error> {
        if let Some(sink) = self.sink.as_mut() {
            sink.abort();
        }
        self.sink.take();
        self.encoder.take();
        self.container.take();
        Err(error)
    }

    /// Flush the encoder and container, then atomically publish the part.
    ///
    /// # Errors
    /// Returns a terminal frame-count, encode, sink, or commit failure. No
    /// partial part is published.
    pub fn finish(self) -> RecordingResult<S::Output, S::Error> {
        self.finish_inner().map(|(output, _)| output)
    }

    fn finish_inner(mut self) -> RecordingResult<(S::Output, CodecTiming), S::Error> {
        if let Some(expected) = self.expected_frames
            && expected != self.frames
        {
            let actual = self.frames;
            return self.fail(RecordingError::FrameCountMismatch { expected, actual });
        }
        let Some(encoder) = self.encoder.take() else {
            return Err(RecordingError::Inactive);
        };
        let finished_encoder = match encoder.finish_with_timing() {
            Ok(finished_encoder) => finished_encoder,
            Err(error) => return self.fail(error.into()),
        };
        self.write_units(finished_encoder.units)?;
        let Some(container) = self.container.take() else {
            return Err(RecordingError::Inactive);
        };
        let finished_container = match container.finish_with_timing(finished_encoder.timing) {
            Ok(finished_container) => finished_container,
            Err(error) => return self.fail(error.into()),
        };
        self.write_container(finished_container.writes)?;
        let output = match self.sink.as_mut() {
            Some(sink) => match sink.commit(finished_container.final_len) {
                Ok(output) => output,
                Err(error) => return self.fail(RecordingError::Sink(error)),
            },
            None => return Err(RecordingError::Inactive),
        };
        self.sink.take();
        Ok((output, finished_encoder.timing))
    }

    /// Flush and publish the part, then write the projected mix sidecar.
    ///
    /// # Errors
    /// Returns a terminal frame-count, encode, sidecar, sink, or commit
    /// failure. The sidecar transaction is aborted on any error.
    pub fn finish_with_sidecar<W>(
        self,
        spec: &MixSidecarSpec,
        mut sidecar_sink: W,
    ) -> RecordingResult<(S::Output, W::Output), S::Error>
    where
        W: RecordingSink<Error = S::Error>,
    {
        let sample_rate = self.sample_rate;
        match self.finish_inner() {
            Err(error) => {
                sidecar_sink.abort();
                Err(error)
            }
            Ok((audio_output, timing)) => {
                let text = match project_mix_sidecar(spec, sample_rate, timing) {
                    Ok(text) => text,
                    Err(error) => {
                        sidecar_sink.abort();
                        return Err(error.into());
                    }
                };
                let bytes = text.as_bytes();
                if let Err(error) = sidecar_sink.write_at(0, bytes) {
                    sidecar_sink.abort();
                    return Err(RecordingError::Sink(error));
                }
                let final_len = u64::try_from(bytes.len()).map_err(|_| {
                    sidecar_sink.abort();
                    RecordingError::FrameCountOverflow
                })?;
                let sidecar_output = match sidecar_sink.commit(final_len) {
                    Ok(out) => out,
                    Err(error) => {
                        sidecar_sink.abort();
                        return Err(RecordingError::Sink(error));
                    }
                };
                Ok((audio_output, sidecar_output))
            }
        }
    }

    /// Flush and publish the part, returning the encoder timing used to finish
    /// it.
    ///
    /// # Errors
    /// Returns a terminal frame-count, encode, sink, or commit failure. No
    /// partial part is published.
    pub fn finish_with_timing(self) -> RecordingResult<(S::Output, CodecTiming), S::Error> {
        self.finish_inner()
    }

    /// Encode and write complete interleaved PCM frames.
    ///
    /// # Errors
    /// Returns a terminal encode or sink failure and aborts the transaction.
    pub fn push(&mut self, samples: &[f32]) -> RecordingResult<(), S::Error> {
        if self.sink.is_none() {
            return Err(RecordingError::Inactive);
        }
        let Ok(frame_delta) = u64::try_from(samples.len() / self.channels) else {
            return self.fail(RecordingError::FrameCountOverflow);
        };
        let Some(next_frames) = self.frames.checked_add(frame_delta) else {
            return self.fail(RecordingError::FrameCountOverflow);
        };
        let units = match self.encoder.as_mut() {
            Some(encoder) => match encoder.push(samples) {
                Ok(units) => units,
                Err(error) => return self.fail(error.into()),
            },
            None => return Err(RecordingError::Inactive),
        };
        self.write_units(units)?;
        self.frames = next_frames;
        Ok(())
    }

    fn write_container(&mut self, writes: Vec<ContainerWrite>) -> RecordingResult<(), S::Error> {
        for write in writes {
            let result = match self.sink.as_mut() {
                Some(sink) => sink.write_at(write.offset, &write.bytes),
                None => return Err(RecordingError::Inactive),
            };
            if let Err(error) = result {
                return self.fail(RecordingError::Sink(error));
            }
        }
        Ok(())
    }

    fn write_units(
        &mut self,
        units: Vec<kithara_encode::EncodedAccessUnit>,
    ) -> RecordingResult<(), S::Error> {
        for unit in units {
            let writes = match self.container.as_mut() {
                Some(container) => match container.push(unit) {
                    Ok(writes) => writes,
                    Err(error) => return self.fail(error.into()),
                },
                None => return Err(RecordingError::Inactive),
            };
            self.write_container(writes)?;
        }
        Ok(())
    }
}

impl<S: RecordingSink> Drop for RecordingCore<S> {
    fn drop(&mut self) {
        if let Some(sink) = self.sink.as_mut() {
            sink.abort();
        }
    }
}

impl<S: RecordingSink> RenderSink for RecordingCore<S> {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.push(samples).map_err(RenderSinkError::new)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use kithara_encode::EncodeConfig;
    use kithara_test_fixtures::unit_fixtures::trim_silence;
    use kithara_test_utils::kithara;

    use super::*;

    struct TestSink {
        aborted: Arc<AtomicBool>,
    }

    impl RecordingSink for TestSink {
        type Error = io::Error;
        type Output = ();

        fn abort(&mut self) {
            self.aborted.store(true, Ordering::Release);
        }

        fn commit(&mut self, _final_len: u64) -> Result<Self::Output, Self::Error> {
            Ok(())
        }

        fn write_at(&mut self, _offset: u64, _bytes: &[u8]) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[kithara::test(native)]
    fn frame_count_overflow_aborts_transaction(trim_silence: Vec<f32>) {
        let aborted = Arc::new(AtomicBool::new(false));
        let config = RecordingConfig::builder()
            .encode(
                EncodeConfig::builder()
                    .sample_rate(48_000)
                    .channels(2)
                    .build(),
            )
            .build();
        let mut recording = RecordingCore::new(
            &config,
            TestSink {
                aborted: Arc::clone(&aborted),
            },
            None,
        )
        .expect("open test recording");
        recording.frames = u64::MAX;

        assert!(matches!(
            recording.push(&trim_silence[..2]),
            Err(RecordingError::FrameCountOverflow)
        ));
        assert!(aborted.load(Ordering::Acquire));
        assert!(matches!(
            recording.push(&trim_silence[..2]),
            Err(RecordingError::Inactive)
        ));
    }
}
