use std::{cell::Cell, collections::VecDeque, mem, num::NonZeroU32};

use kithara_signal::AudioSpec;
use kithara_test_utils::kithara;

use super::{Drain, LiveConsumer, LiveProducer, LiveSender};
use crate::LiveOutput;

fn stereo(rate: u32) -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(rate).expect("sample rate"))
}

#[derive(Default)]
struct Feed {
    closed: Cell<bool>,
    writing: Cell<bool>,
    wakes: Cell<usize>,
}

struct Guard<'writing>(&'writing Cell<bool>);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl LiveProducer for Feed {
    type Formats = VecDeque<(u64, AudioSpec)>;
    type Pcm = VecDeque<[f32; 2]>;

    fn try_enter(&self) -> Option<impl Drop + '_> {
        if self.closed.get() {
            return None;
        }
        assert!(!self.writing.replace(true));
        Some(Guard(&self.writing))
    }

    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool {
        assert!(self.writing.get());
        if formats.len() == formats.capacity() {
            self.closed.set(true);
            return false;
        }
        formats.push_back((frame, spec));
        true
    }

    fn send(
        &self,
        pcm: &mut Self::Pcm,
        frame: u64,
        frames: usize,
        left: &[f32],
        right: &[f32],
    ) -> usize {
        assert!(self.writing.get());
        assert_eq!(frame, u64::try_from(pcm.len()).expect("frame"));
        let count = frames
            .min(left.len())
            .min(right.len())
            .min(pcm.capacity() - pcm.len());
        pcm.extend(left.iter().zip(right).take(count).map(|(&l, &r)| [l, r]));
        count
    }

    fn finish(&self) {
        self.closed.set(true);
    }

    fn defer(&self) {
        assert!(!self.writing.get());
        self.wakes.set(self.wakes.get() + 1);
    }
}

#[derive(Default)]
struct Sink {
    pcm: VecDeque<[f32; 2]>,
    formats: VecDeque<(u64, AudioSpec)>,
    blocks: Vec<(AudioSpec, Vec<f32>)>,
    frames: u64,
    closed: bool,
    overflow_on_finish: bool,
}

impl LiveConsumer for Sink {
    type Error = &'static str;

    fn check(&self) -> Result<(), Self::Error> {
        if self.overflow_on_finish && self.is_finished() {
            return Err("overflow");
        }
        Ok(())
    }

    fn pop(&mut self, scratch: &mut [f32]) -> usize {
        let count = self.pcm.len().min(scratch.len() / 2);
        for (frame, samples) in self.pcm.drain(..count).zip(scratch.chunks_exact_mut(2)) {
            samples.copy_from_slice(&frame);
        }
        count * 2
    }

    fn is_finished(&self) -> bool {
        self.closed && self.pcm.is_empty()
    }

    fn apply_boundary(&mut self) -> Result<bool, Self::Error> {
        let Some(&(frame, spec)) = self.formats.front() else {
            return Ok(false);
        };
        if frame > self.frames {
            return Ok(false);
        }
        self.formats.pop_front();
        self.blocks.push((spec, Vec::new()));
        Ok(true)
    }

    fn next_span<'a>(&mut self, samples: &'a [f32]) -> &'a [f32] {
        let count = self.formats.front().map_or(samples.len(), |&(frame, _)| {
            usize::try_from(frame - self.frames).expect("distance") * 2
        });
        &samples[..count.min(samples.len())]
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error> {
        self.frames += u64::try_from(samples.len() / 2).expect("frames");
        self.blocks.last_mut().expect("format").1.extend(samples);
        Ok(())
    }
}

#[kithara::test]
fn finish_drains_only_accepted_frames_and_trailing_formats() {
    let first = stereo(48_000);
    let second = stereo(44_100);
    let last = stereo(32_000);
    let mut sender = LiveSender::new(
        Feed::default(),
        first,
        VecDeque::with_capacity(3),
        VecDeque::with_capacity(2),
    );
    sender.write_stereo(0, &[], &[]);
    sender.reconfigure(first);
    assert_eq!(sender.producer.wakes.get(), 0);
    sender.write_stereo(1, &[1.0], &[-1.0]);
    sender.reconfigure(second);
    sender.write_stereo(3, &[2.0, 3.0, 4.0], &[-2.0, -3.0, -4.0]);
    sender.write_stereo(1, &[5.0], &[-5.0]);
    sender.reconfigure(last);
    assert_eq!(sender.formats, VecDeque::from([(1, second), (3, last)]));
    sender.producer.finish();
    sender.reconfigure(first);
    sender.write_stereo(1, &[6.0], &[-6.0]);
    assert_eq!(sender.producer.wakes.get(), 5);

    let mut sink = Sink {
        pcm: mem::take(&mut sender.pcm),
        formats: mem::take(&mut sender.formats),
        blocks: vec![(first, Vec::new())],
        closed: sender.producer.closed.get(),
        ..Sink::default()
    };
    let mut scratch = [0.0; 4];
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Finished));
    assert_eq!(
        sink.blocks,
        [
            (first, vec![1.0, -1.0]),
            (second, vec![2.0, -2.0, 3.0, -3.0]),
            (last, vec![]),
        ]
    );
}

#[kithara::test]
fn rejected_format_keeps_the_last_queued_spec_and_defers_the_failure() {
    let mut sender = LiveSender::new(
        Feed::default(),
        stereo(48_000),
        VecDeque::with_capacity(1),
        VecDeque::with_capacity(2),
    );
    sender.reconfigure(stereo(44_100));
    sender.reconfigure(stereo(32_000));
    sender.reconfigure(stereo(48_000));
    assert_eq!(sender.spec, stereo(32_000));
    assert_eq!(sender.producer.wakes.get(), 3);
    assert!(sender.producer.closed.get());
}

#[kithara::test]
fn a_short_channel_places_the_boundary_after_the_last_complete_pair() {
    let first = stereo(48_000);
    let second = stereo(44_100);
    let mut sender = LiveSender::new(
        Feed::default(),
        first,
        VecDeque::with_capacity(3),
        VecDeque::with_capacity(1),
    );
    sender.write_stereo(2, &[1.0, 2.0], &[-1.0]);
    sender.reconfigure(second);
    sender.write_stereo(1, &[3.0], &[-3.0]);
    assert_eq!(sender.formats, VecDeque::from([(1, second)]));
    assert_eq!(sender.pcm, VecDeque::from([[1.0, -1.0], [3.0, -3.0]]));
    assert_eq!(sender.frames, 2);
}

#[kithara::test]
fn the_last_write_failure_precedes_successful_finish() {
    let mut sink = Sink {
        pcm: VecDeque::from([[0.5, -0.5]]),
        formats: VecDeque::from([(1, stereo(44_100)), (1, stereo(32_000))]),
        blocks: vec![(stereo(48_000), Vec::new())],
        closed: true,
        overflow_on_finish: true,
        ..Sink::default()
    };
    assert_eq!(sink.drain(&mut [0.0; 2]), Err("overflow"));
    assert_eq!(sink.frames, 1);
    assert_eq!(
        sink.blocks,
        [
            (stereo(48_000), vec![0.5, -0.5]),
            (stereo(44_100), vec![]),
            (stereo(32_000), vec![]),
        ]
    );
}

#[kithara::test]
fn an_open_empty_ring_yields_between_format_changes() {
    let mut sink = Sink {
        formats: VecDeque::from([(0, stereo(44_100)), (0, stereo(32_000))]),
        ..Sink::default()
    };
    let mut scratch = [0.0; 2];
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(sink.blocks.len(), 1);
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(sink.blocks.len(), 2);
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Waiting));
}
