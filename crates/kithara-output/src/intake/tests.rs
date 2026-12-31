use std::{cell::Cell, mem, num::NonZeroU32};

use kithara_test_utils::kithara;

use super::{
    AudioSpec, Drain, LiveConsumer, LiveIntakeControl, LiveOutput, LiveProducer, LiveReceiver,
    LiveSender, NonZeroUsize,
};

fn stereo(rate: u32) -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(rate).expect("sample rate"))
}

#[derive(Default)]
struct Feed {
    wakes: Cell<usize>,
    control: LiveIntakeControl,
}

type Marker = (u64, Option<AudioSpec>);

impl LiveProducer for Feed {
    type Markers = Vec<Marker>;
    type Pcm = usize;

    fn defer(&self) {
        assert!(self.control.try_enter_write().is_some() || !self.control.is_accepting());
        self.wakes.set(self.wakes.get() + 1);
    }

    fn intake(&self) -> &LiveIntakeControl {
        &self.control
    }

    fn queue(markers: &mut Vec<Marker>, frame: u64, spec: AudioSpec) -> bool {
        if markers.len() == markers.capacity() {
            return false;
        }
        markers.push((frame, Some(spec)));
        true
    }

    fn send(
        &self,
        accepted: &mut usize,
        _: &mut Vec<Marker>,
        _: u64,
        frames: usize,
        _: &[f32],
        _: &[f32],
    ) -> usize {
        assert!(self.control.try_enter_write().is_none());
        assert!(*accepted <= frames);
        *accepted
    }
}

struct Sink<'control> {
    control: &'control LiveIntakeControl,
    blocks: Vec<(AudioSpec, Vec<f32>)>,
}

impl LiveConsumer for Sink<'_> {
    type Error = &'static str;

    fn boundary(&mut self, spec: Option<AudioSpec>) -> Result<(), Self::Error> {
        self.blocks.push((spec.expect("format"), Vec::new()));
        Ok(())
    }

    fn check(&self) -> Result<(), Self::Error> {
        if self.control.is_generation_overflowed() {
            return Err("overflow");
        }
        Ok(())
    }

    fn intake(&self) -> &LiveIntakeControl {
        self.control
    }

    fn push(&mut self, samples: &[f32]) -> Result<(), Self::Error> {
        self.blocks.last_mut().expect("format").1.extend(samples);
        Ok(())
    }
}

#[kithara::test]
fn finish_drains_only_accepted_frames_and_trailing_formats() {
    let first = stereo(48_000);
    let second = stereo(44_100);
    let last = stereo(32_000);
    let (mut tx, mut rx) = LiveSender::channel(
        Feed::default(),
        first,
        (6, 4),
        NonZeroUsize::new(2).expect("formats"),
        |_| Ok::<_, ()>((1, [1.0, -1.0, 2.0, -2.0, 3.0, -3.0].into_iter())),
        |n| Ok(vec![0.0; n]),
        |n, _| (Vec::with_capacity(n), Vec::new().into_iter()),
    )
    .expect("channel");
    tx.write_stereo(0, &[], &[]);
    tx.reconfigure(first);
    tx.write_stereo(1, &[1.0], &[-1.0]);
    tx.reconfigure(second);
    tx.pcm = 2;
    tx.write_stereo(3, &[2.0, 3.0, 4.0], &[-2.0, -3.0, -4.0]);
    tx.pcm = 0;
    tx.write_stereo(1, &[5.0], &[-5.0]);
    tx.reconfigure(last);
    assert_eq!(tx.producer.wakes.get(), 5);
    assert_eq!(tx.markers, [(1, Some(second)), (3, Some(last))]);
    tx.producer.control.finish();
    tx.reconfigure(first);
    tx.write_stereo(1, &[], &[]);
    assert_eq!(tx.producer.wakes.get(), 5);
    rx.markers = mem::take(&mut tx.markers).into_iter();
    let mut sink = Sink {
        control: &tx.producer.control,
        blocks: vec![(first, Vec::new())],
    };
    let pop = |pcm: &mut std::array::IntoIter<f32, 6>, scratch: &mut [f32]| {
        let n = scratch.len().min(pcm.len());
        for (out, sample) in scratch.iter_mut().zip(pcm) {
            *out = sample;
        }
        n
    };
    assert_eq!(rx.drain(&mut sink, pop), Ok(Drain::Progress));
    assert_eq!(rx.drain(&mut sink, pop), Ok(Drain::Finished));
    assert_eq!(
        sink.blocks,
        [
            (first, vec![1.0, -1.0]),
            (second, vec![2.0, -2.0, 3.0, -3.0]),
            (last, vec![])
        ]
    );
}

#[kithara::test]
fn accepted_markers_precede_overflow_between_passes() {
    let spec = stereo(44_100);
    let control = LiveIntakeControl::default();
    let mut sink = Sink {
        control: &control,
        blocks: Vec::new(),
    };
    let mut rx = LiveReceiver {
        scratch: [0.0; 2],
        pcm: (),
        markers: [(0, Some(spec)), (0, Some(stereo(32_000)))].into_iter(),
        pending: None,
        frames: 0,
    };
    let guard = control.try_enter_write().expect("admitted");
    control.finish();
    assert_eq!(rx.drain(&mut sink, |_, _| 0), Ok(Drain::Progress));
    assert_eq!(sink.blocks.len(), 1);
    control.format_overflow();
    drop(guard);
    assert_eq!(rx.drain(&mut sink, |_, _| 0), Err("overflow"));
    assert_eq!(sink.blocks, [(spec, vec![]), (stereo(32_000), vec![])]);
}
