use kithara_signal::AudioSpec;

use crate::LiveOutput;

/// Storage and pressure policy for a single real-time producer.
///
/// All operations must be bounded. Only the producer writes to either ring.
pub trait LiveProducer: Send + 'static {
    /// Preallocated stereo sample producer.
    type Pcm: Send + 'static;
    /// Preallocated format marker producer.
    type Formats: Send + 'static;

    /// Guard a nonempty PCM write against terminal drain while admission is open.
    fn try_begin_write(&self, frames: usize) -> Option<impl Drop + '_>;

    /// Guard a changed format against terminal drain while admission is open.
    fn try_begin_format(&self, current: AudioSpec, spec: AudioSpec) -> Option<impl Drop + '_>;

    /// Return true only if the boundary entered the queue.
    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool;

    /// Publish complete frames and return the accepted frame count.
    /// Report pressure before returning, including rejection of the whole block.
    fn send(
        &self,
        pcm: &mut Self::Pcm,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize;

    /// Close admission and defer a final worker pass.
    fn finish(&self);

    /// Request a worker pass without unparking the worker.
    fn defer(&self);
}

/// Preallocated PCM and format producers on one accepted-frame timeline.
#[non_exhaustive]
pub struct LiveSender<P: LiveProducer> {
    producer: P,
    spec: AudioSpec,
    pcm: P::Pcm,
    formats: P::Formats,
    frames: u64,
}

impl<P: LiveProducer> LiveSender<P> {
    /// Bind empty rings to the initial worker format before real-time delivery.
    #[must_use]
    pub fn new(producer: P, spec: AudioSpec, pcm: P::Pcm, formats: P::Formats) -> Self {
        Self {
            producer,
            spec,
            pcm,
            formats,
            frames: 0,
        }
    }
}

impl<P: LiveProducer> LiveOutput for LiveSender<P> {
    fn reconfigure(&mut self, spec: AudioSpec) {
        let Some(guard) = self.producer.try_begin_format(self.spec, spec) else {
            return;
        };
        if self.producer.queue(&mut self.formats, self.frames, spec) {
            self.spec = spec;
        }
        drop(guard);
        self.producer.defer();
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        let Some(guard) = self.producer.try_begin_write(frames) else {
            return;
        };
        let accepted = self
            .producer
            .send(&mut self.pcm, self.frames, frames, left, right);
        self.frames = self
            .frames
            .saturating_add(u64::try_from(accepted).unwrap_or(u64::MAX));
        drop(guard);
        self.producer.defer();
    }
}

impl<P: LiveProducer> Drop for LiveSender<P> {
    fn drop(&mut self) {
        self.producer.finish();
    }
}

/// Result of one bounded PCM drain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Drain {
    /// The worker consumed PCM or a boundary and can run again.
    Progress,
    /// The worker needs more input.
    Waiting,
    /// Admission closed and all accepted frames and boundaries were consumed.
    Finished,
}

/// Worker policy for PCM and ordered boundaries on one frame timeline.
pub trait LiveConsumer {
    /// Terminal intake or sink failure.
    type Error;

    /// # Errors
    /// Return any latched producer failure.
    fn check(&self) -> Result<(), Self::Error>;

    /// Copy whole stereo frames into scratch and return the sample count.
    fn pop(&mut self, scratch: &mut [f32]) -> usize;

    /// Return true only after admission closes, the writer exits and PCM drains.
    fn is_finished(&self) -> bool;

    /// Apply one due boundary, also at the end of a block.
    /// # Errors
    /// Keep a failed format pending and return the sink error.
    fn apply_boundary(&mut self) -> Result<bool, Self::Error>;

    /// Return the prefix up to the next boundary. An empty prefix must
    /// leave a due boundary for the next call to `apply_boundary`.
    fn next_span<'a>(&mut self, samples: &'a [f32]) -> &'a [f32];

    /// # Errors
    /// Return a sink failure when the span cannot be committed.
    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error>;

    /// Drain one scratch buffer. While admission is open, process at most
    /// one trailing boundary per pass. On the final pass, apply all trailing
    /// boundaries before checking for failures raised during the pass.
    /// # Errors
    /// Return an intake, boundary, or sink failure before finalization.
    fn drain(&mut self, scratch: &mut [f32]) -> Result<Drain, Self::Error> {
        self.check()?;
        let taken = self.pop(scratch);
        let mut samples = &scratch[..taken];
        while !samples.is_empty() {
            if self.apply_boundary()? {
                continue;
            }
            let span = self.next_span(samples);
            if !span.is_empty() {
                self.push(span)?;
                samples = &samples[span.len()..];
            }
        }
        if self.is_finished() {
            while self.apply_boundary()? {}
            self.check()?;
            return Ok(Drain::Finished);
        }
        if self.apply_boundary()? || taken > 0 {
            Ok(Drain::Progress)
        } else {
            Ok(Drain::Waiting)
        }
    }
}

#[cfg(test)]
mod tests;
