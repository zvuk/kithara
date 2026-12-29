use std::num::{NonZeroU32, NonZeroUsize};

use kithara_output::{LiveConsumer, LiveOutput};
use kithara_pcm_intake::{FormatChange, STEREO_CHANNELS, pop_stereo_scratch};
use kithara_platform::sync::{Arc, mpsc};
use kithara_signal::{AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_worker::{Task, TickResult, Wake, Worker, WorkerConfig};
use ringbuf::{HeapRb, traits::Split};

use super::BroadcastTask;
use crate::{
    BroadcastConfig, BroadcastError, BroadcastOutput,
    server::{self, Origin},
    service::feed::{BroadcastFeed, Control},
    window::PlaylistSnapshot,
};

fn stereo(rate: u32) -> AudioSpec {
    AudioSpec::stereo(NonZeroU32::new(rate).expect("sample rate"))
}

fn task(frames: usize, generations: usize) -> (BroadcastOutput, BroadcastTask<TestPools>) {
    let capacity = NonZeroUsize::new(frames).expect("frames");
    let config = BroadcastConfig::builder(Worker::new(WorkerConfig::new()), pools())
        .sample_rate(48_000)
        .buffer_frames(capacity)
        .tick_frames(capacity)
        .generation_capacity(NonZeroUsize::new(generations).expect("generations"))
        .build();
    let len = frames * STEREO_CHANNELS;
    let (samples, pcm) = config.pools.ring::<f32>(len).expect("test PCM ring");
    let scratch = config.pools.get_with_len::<f32>(len).expect("test scratch");
    let (formats, changes) = HeapRb::new(config.generation_capacity.get()).split();
    let (completed, _) = mpsc::channel();
    let origin = Arc::new(Origin::new(
        Arc::from(server::master_playlist(config.bit_rate)),
        PlaylistSnapshot::empty(),
    ));
    let control = Arc::new(Control::default());
    let output = BroadcastOutput::new(
        BroadcastFeed {
            control: Arc::clone(&control),
            wake: Wake::default(),
        },
        AudioSpec::new(
            ChannelLayout::unspecified(config.channels),
            NonZeroU32::new(config.sample_rate).expect("rate"),
        ),
        samples,
        formats,
    );
    let task = BroadcastTask::new(config, pcm, changes, control, scratch, completed, origin)
        .expect("test broadcast task");
    (output, task)
}

#[kithara::test(native)]
fn a_short_channel_places_the_boundary_after_the_last_complete_pair() {
    let (mut output, mut task) = task(3, 1);
    let stream = &mut task.stream;
    let second = stereo(44_100);
    output.write_stereo(0, &[], &[]);
    output.write_stereo(2, &[1.0, 2.0], &[-1.0]);
    output.reconfigure(second);
    output.write_stereo(1, &[3.0], &[-3.0]);

    let mut scratch = [0.0; 6];
    assert_eq!(pop_stereo_scratch(&mut stream.pcm, &mut scratch), 4);
    assert_eq!(&scratch[..4], &[1.0, -1.0, 3.0, -3.0]);
    assert_eq!(stream.control.dropped(), 2);
    assert_eq!(stream.formats.due_format(0), None);
    assert_eq!(
        stream.formats.due_format(1),
        Some(FormatChange {
            spec: second,
            frame: 1,
        })
    );
}

#[kithara::test(native)]
fn full_ring_counts_missing_samples_and_places_formats_after_accepted_frames() {
    let (mut output, mut task) = task(2, 1);
    let stream = &mut task.stream;
    let second = stereo(44_100);
    output.write_stereo(3, &[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
    output.write_stereo(1, &[4.0], &[-4.0]);
    output.reconfigure(second);
    output.reconfigure(second);
    assert_eq!(stream.control.dropped(), 4);
    assert!(!stream.control.intake.is_generation_overflowed());
    output.reconfigure(stereo(48_000));
    assert!(stream.control.intake.is_generation_overflowed());
    assert!(!stream.control.intake.is_accepting());

    let mut scratch = [0.0; 4];
    assert_eq!(pop_stereo_scratch(&mut stream.pcm, &mut scratch), 4);
    assert_eq!(scratch, [1.0, -1.0, 2.0, -2.0]);
    assert_eq!(stream.formats.due_format(1), None);
    let change = FormatChange {
        spec: second,
        frame: 2,
    };
    assert_eq!(stream.formats.due_format(2), Some(change));
    output.write_stereo(1, &[5.0], &[-5.0]);
    assert_eq!(pop_stereo_scratch(&mut stream.pcm, &mut scratch), 0);
}

#[kithara::test(native)]
fn a_format_inside_one_block_splits_generations_without_losing_frames() {
    let (mut output, mut task) = task(4_096, 2);
    let samples = [0.1; 4_096];
    output.write_stereo(1_025, &samples, &samples);
    output.reconfigure(stereo(44_100));
    output.write_stereo(samples.len() - 1_025, &samples, &samples);
    drop(output);
    assert_eq!(task.tick(), TickResult::Done);
    assert!(task.stream.origin.last_error().is_none());
    assert_eq!(task.stream.frames, 4_096);
    let snapshot = task.stream.origin.snapshot.load();
    assert!(snapshot.is_finished);
    assert_eq!(snapshot.segments.len(), 2);
    assert_eq!(snapshot.segments[0].timescale, 48_000);
    assert_eq!(snapshot.segments[1].timescale, 44_100);
    assert!(!snapshot.segments[0].discontinuity);
    assert!(snapshot.segments[1].discontinuity);
    assert_eq!(task.stream.control.dropped(), 0);
}

#[kithara::test(native)]
fn a_failed_format_stops_at_its_boundary_and_remains_pending_on_empty_input() {
    let (mut output, mut task) = task(4_096, 2);
    let samples = [0.1; 8];
    output.write_stereo(3, &samples, &samples);
    output.reconfigure(AudioSpec::new(
        ChannelLayout::unspecified(1),
        NonZeroU32::new(44_100).expect("rate"),
    ));
    output.write_stereo(5, &samples, &samples);
    for _ in 0..2 {
        assert!(matches!(
            task.stream.drain(&mut task.scratch),
            Err(BroadcastError::LiveChannelCount { channels: 1 })
        ));
        assert_eq!(task.stream.frames, 3);
    }
}

#[kithara::test(native)]
fn format_overflow_is_terminal_even_with_an_empty_pcm_ring() {
    let (mut output, mut task) = task(4_096, 2);
    output.write_stereo(3, &[], &[]);
    output.reconfigure(stereo(44_100));
    output.reconfigure(stereo(48_000));
    assert!(task.stream.control.intake.is_accepting());
    output.reconfigure(stereo(32_000));
    assert!(!task.stream.control.intake.is_accepting());
    output.write_stereo(1, &[], &[]);
    assert!(matches!(
        task.stream.drain(&mut task.scratch),
        Err(BroadcastError::GenerationQueueOverflow { capacity: 2 })
    ));
    assert_eq!(task.tick(), TickResult::Done);
    assert_eq!(task.stream.control.dropped(), 6);
    assert!(task.stream.origin.last_error().is_some());
    assert!(task.stream.origin.snapshot.load().is_finished);
}
