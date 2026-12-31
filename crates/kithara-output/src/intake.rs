use std::num::{NonZeroU64, NonZeroUsize};

use kithara_signal::AudioSpec;

use crate::LiveOutput;

mod control;

pub use control::LiveIntakeControl;

type Channel<Tx, C, B, M> = (Tx, LiveReceiver<C, B, M>);

/// Bounded operations on the producer's preallocated storage.
pub trait LiveProducer: Send + 'static {
    type Markers: Send + 'static;
    type Pcm: Send + 'static;

    fn defer(&self);
    fn intake(&self) -> &LiveIntakeControl;
    fn queue(markers: &mut Self::Markers, frame: u64, spec: AudioSpec) -> bool;

    /// Apply pressure policy and return the number of complete frames sent.
    fn send(
        &self,
        pcm: &mut Self::Pcm,
        markers: &mut Self::Markers,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize;
}

/// Single producer for PCM, formats and consumer split positions.
#[non_exhaustive]
pub struct LiveSender<P: LiveProducer> {
    spec: AudioSpec,
    markers: P::Markers,
    producer: P,
    pcm: P::Pcm,
}

impl<P: LiveProducer> LiveSender<P> {
    /// Allocate the PCM ring, worker scratch and marker rings before delivery.
    /// Reserve a split for each queued or in-flight frame and the final edge.
    /// # Errors
    /// Return the first pool error.
    pub fn channel<C, B, M, E, R, S, F>(
        producer: P,
        spec: AudioSpec,
        (buffer, tick): (usize, usize),
        generations: NonZeroUsize,
        ring: R,
        scratch: S,
        markers: F,
    ) -> Result<Channel<Self, C, B, M>, E>
    where
        R: FnOnce(usize) -> Result<(P::Pcm, C), E>,
        S: FnOnce(usize) -> Result<B, E>,
        F: FnOnce(usize, usize) -> (P::Markers, M),
    {
        let scratch = scratch(tick)?;
        let (pcm, reader) = ring(buffer)?;
        let positions = buffer / 2 + tick.min(buffer) / 2 + 1;
        let (markers, changes) = markers(generations.get(), positions);
        Ok((
            Self {
                spec,
                markers,
                producer,
                pcm,
            },
            LiveReceiver {
                scratch,
                pcm: reader,
                markers: changes,
                pending: None,
                frames: 0,
            },
        ))
    }
}

impl<P: LiveProducer> LiveOutput for LiveSender<P> {
    #[cfg_attr(all(rtsan, not(rtsan_standalone)), sanitize(realtime = "nonblocking"))]
    fn reconfigure(&mut self, spec: AudioSpec) {
        if spec == self.spec {
            return;
        }
        let intake = self.producer.intake();
        let Some(guard) = intake.try_enter_write() else {
            return;
        };
        if P::queue(&mut self.markers, intake.frames(), spec) {
            self.spec = spec;
        } else {
            intake.format_overflow();
        }
        drop(guard);
        self.producer.defer();
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        if frames == 0 {
            return;
        }
        let intake = self.producer.intake();
        let Some(guard) = intake.try_enter_write() else {
            return;
        };
        let frame = intake.frames();
        let accepted =
            self.producer
                .send(&mut self.pcm, &mut self.markers, frame, frames, left, right);
        intake.publish(frame.saturating_add(u64::try_from(accepted).unwrap_or(u64::MAX)));
        drop(guard);
        self.producer.defer();
    }
}

impl<P: LiveProducer> Drop for LiveSender<P> {
    fn drop(&mut self) {
        self.producer.intake().finish();
        self.producer.defer();
    }
}

/// Result of one bounded PCM drain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Drain {
    Progress,
    Waiting,
    Finished,
}

/// Worker policy for one live output.
pub trait LiveConsumer {
    type Error;

    /// Apply a format change or a consumer split at the current frame.
    /// # Errors
    /// Return the sink failure and keep this boundary pending.
    fn boundary(&mut self, spec: Option<AudioSpec>) -> Result<(), Self::Error>;

    /// # Errors
    /// Return a latched producer failure before final commit.
    fn check(&self) -> Result<(), Self::Error>;

    fn intake(&self) -> &LiveIntakeControl;

    /// Limit a span to the next consumer split.
    fn limit(&self) -> Option<NonZeroU64> {
        None
    }

    /// # Errors
    /// Return a sink error if the span fails.
    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error>;
}

/// Worker storage and cursor on the accepted-frame timeline.
#[non_exhaustive]
pub struct LiveReceiver<C, B, M> {
    scratch: B,
    pcm: C,
    markers: M,
    pending: Option<(u64, Option<AudioSpec>)>,
    frames: u64,
}

impl<C, B: AsMut<[f32]>, M: Iterator<Item = (u64, Option<AudioSpec>)>> LiveReceiver<C, B, M> {
    /// Drain one block. Apply accepted boundaries before a terminal error.
    /// # Panics
    /// Panic if the reader reports a partial frame or more samples than fit.
    /// # Errors
    /// Return the first sink error or the final intake failure.
    pub fn drain<S, F>(&mut self, sink: &mut S, pop: F) -> Result<Drain, S::Error>
    where
        S: LiveConsumer,
        F: FnOnce(&mut C, &mut [f32]) -> usize,
    {
        let scratch = self.scratch.as_mut();
        let taken = pop(&mut self.pcm, scratch);
        assert_eq!(taken % 2, 0, "PCM storage must return whole stereo frames");
        let mut samples = &scratch[..taken];
        loop {
            let finished = samples.is_empty() && sink.intake().is_finished(self.frames);
            if self.pending.is_none() {
                self.pending = self.markers.next();
            }
            if let Some((at, spec)) = self.pending
                && at <= self.frames
            {
                sink.boundary(spec)?;
                self.pending = None;
                if samples.is_empty() && !finished {
                    return Ok(Drain::Progress);
                }
                continue;
            }
            if finished {
                sink.check()?;
                return Ok(Drain::Finished);
            }
            if samples.is_empty() {
                return Ok(if taken != 0 {
                    Drain::Progress
                } else {
                    Drain::Waiting
                });
            }
            let boundary = self.pending.map(|(at, _)| at - self.frames);
            let count = span_frames(samples.len() / 2, boundary, sink.limit());
            let (span, rest) = samples.split_at(count * 2);
            sink.push(span)?;
            self.frames = self
                .frames
                .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
            samples = rest;
        }
    }

    /// Return the number of frames the sink has consumed.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }
}

fn span_frames(available: usize, boundary: Option<u64>, limit: Option<NonZeroU64>) -> usize {
    boundary
        .into_iter()
        .chain(limit.map(NonZeroU64::get))
        .filter_map(|frames| usize::try_from(frames).ok())
        .fold(available, usize::min)
}

#[cfg(test)]
mod tests;
