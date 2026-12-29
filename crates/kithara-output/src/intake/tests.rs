use std::{cell::Cell, collections::VecDeque, num::NonZeroU32};

use kithara_signal::AudioSpec;
use kithara_test_utils::kithara;

use super::{Drain, LiveConsumer, LiveProducer, LiveSender};
use crate::LiveOutput;

fn stereo(rate: u32) -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(rate).expect("sample rate"))
}

#[derive(Default)]
struct Feed {
    accepted: Cell<usize>,
    reject_format: Cell<bool>,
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

impl Feed {
    fn enter(&self) -> Option<Guard<'_>> {
        if self.closed.get() {
            return None;
        }
        assert!(!self.writing.replace(true));
        Some(Guard(&self.writing))
    }
}

impl LiveProducer for Feed {
    type Formats = VecDeque<(u64, AudioSpec)>;
    type Pcm = VecDeque<[f32; 2]>;

    fn try_begin_write(&self, _frames: usize) -> Option<impl Drop + '_> {
        self.enter()
    }

    fn try_begin_format(&self, _current: AudioSpec, _spec: AudioSpec) -> Option<impl Drop + '_> {
        self.enter()
    }

    fn queue(&self, formats: &mut Self::Formats, frame: u64, spec: AudioSpec) -> bool {
        assert!(self.writing.get());
        if self.reject_format.get() {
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
        let count = self.accepted.get();
        assert!(count <= frames);
        pcm.extend(left.iter().zip(right).take(count).map(|(&l, &r)| [l, r]));
        count
    }

    fn finish(&self) {
        self.closed.set(true);
        self.defer();
    }

    fn defer(&self) {
        assert!(!self.writing.get());
        self.wakes.set(self.wakes.get() + 1);
    }
}

enum Step {
    Span(usize),
    Format(AudioSpec),
}

#[derive(Default)]
struct Sink {
    reads: VecDeque<Vec<f32>>,
    steps: VecDeque<Step>,
    blocks: Vec<(AudioSpec, Vec<f32>)>,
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
        let samples = self.reads.pop_front().unwrap_or_default();
        scratch[..samples.len()].copy_from_slice(&samples);
        samples.len()
    }

    fn is_finished(&self) -> bool {
        self.closed && self.reads.is_empty()
    }

    fn apply_boundary(&mut self) -> Result<bool, Self::Error> {
        let Some(&Step::Format(spec)) = self.steps.front() else {
            return Ok(false);
        };
        self.steps.pop_front();
        self.blocks.push((spec, Vec::new()));
        Ok(true)
    }

    fn next_span<'a>(&mut self, samples: &'a [f32]) -> &'a [f32] {
        let Some(Step::Span(count)) = self.steps.pop_front() else {
            panic!("expected a scripted span");
        };
        &samples[..count]
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error> {
        self.blocks.last_mut().expect("format").1.extend(samples);
        Ok(())
    }
}

#[kithara::test]
fn sender_places_formats_after_accepted_frames_and_stops_on_close() {
    let first = stereo(48_000);
    let second = stereo(44_100);
    let last = stereo(32_000);
    let mut sender = LiveSender::new(Feed::default(), first, VecDeque::new(), VecDeque::new());
    sender.producer.accepted.set(1);
    sender.write_stereo(1, &[1.0], &[-1.0]);
    sender.reconfigure(second);
    sender.producer.accepted.set(2);
    sender.write_stereo(3, &[2.0, 3.0, 4.0], &[-2.0, -3.0, -4.0]);
    sender.producer.accepted.set(0);
    sender.write_stereo(1, &[5.0], &[-5.0]);
    sender.reconfigure(last);
    assert_eq!(sender.formats, VecDeque::from([(1, second), (3, last)]));
    assert_eq!(sender.producer.wakes.get(), 5);
    sender.producer.finish();
    sender.reconfigure(first);
    sender.write_stereo(1, &[6.0], &[-6.0]);
    assert_eq!(sender.producer.wakes.get(), 6);

    assert_eq!(
        sender.pcm,
        VecDeque::from([[1.0, -1.0], [2.0, -2.0], [3.0, -3.0]])
    );
}

#[kithara::test]
fn drain_applies_formats_between_spans_and_after_the_last_read() {
    let first = stereo(48_000);
    let second = stereo(44_100);
    let last = stereo(32_000);
    let mut sink = Sink {
        reads: VecDeque::from([vec![1.0, -1.0, 2.0, -2.0], vec![3.0, -3.0]]),
        steps: VecDeque::from([
            Step::Span(2),
            Step::Format(second),
            Step::Span(2),
            Step::Span(2),
            Step::Format(last),
        ]),
        blocks: vec![(first, Vec::new())],
        closed: true,
        ..Sink::default()
    };
    let mut scratch = [0.0; 4];
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(
        sink.blocks,
        [(first, vec![1.0, -1.0]), (second, vec![2.0, -2.0])]
    );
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
        VecDeque::new(),
        VecDeque::new(),
    );
    sender.reconfigure(stereo(44_100));
    sender.reconfigure(stereo(32_000));
    sender.producer.reject_format.set(true);
    sender.reconfigure(stereo(48_000));
    assert_eq!(sender.spec, stereo(32_000));
    assert_eq!(sender.producer.wakes.get(), 3);
    assert_eq!(sender.formats.len(), 2);
}

#[kithara::test]
fn the_last_write_failure_precedes_successful_finish() {
    let mut sink = Sink {
        reads: VecDeque::from([vec![0.5, -0.5]]),
        steps: VecDeque::from([
            Step::Span(2),
            Step::Format(stereo(44_100)),
            Step::Format(stereo(32_000)),
        ]),
        blocks: vec![(stereo(48_000), Vec::new())],
        closed: true,
        overflow_on_finish: true,
    };
    assert_eq!(sink.drain(&mut [0.0; 2]), Err("overflow"));
    assert!(sink.steps.is_empty());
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
        steps: VecDeque::from([Step::Format(stereo(44_100)), Step::Format(stereo(32_000))]),
        ..Sink::default()
    };
    let mut scratch = [0.0; 2];
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(sink.blocks.len(), 1);
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Progress));
    assert_eq!(sink.blocks.len(), 2);
    assert_eq!(sink.drain(&mut scratch), Ok(Drain::Waiting));
}
