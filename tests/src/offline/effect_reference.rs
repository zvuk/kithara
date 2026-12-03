use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    effects::{DeckEffect, FxParamChange, FxParamDescriptor, LimiterConfig, PeakLimiter},
    output::LiveOutput,
    platform::{time::Duration, tokio},
    play::{DeckMixSettings, MixTapWriter},
    queue::QueueControl,
    signal::AudioSpec,
};

use crate::{
    bufpool_ext::{TestPools, pools},
    mock::PcmDeck,
    offline::{OfflinePlayer, OfflinePlayerOptions, host::TapProbe, load_source},
    pcm_oracle::Audio,
    usdt_trace,
};

const BLOCK: usize = 512;
const PREROLL: usize = BLOCK * 96;

struct CapturedEffect {
    inner: Box<dyn DeckEffect>,
    input: MixTapWriter,
}

impl DeckEffect for CapturedEffect {
    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        self.input.write_stereo(input[0].len(), input[0], input[1]);
        self.inner.process(input, wet);
    }

    delegate::delegate! {
        to self.inner {
            fn parameters(&self) -> &[FxParamDescriptor];
            fn set(&mut self, change: FxParamChange);
            fn reset(&mut self);
            fn tail_exhausted(&self) -> bool;
            fn update_sample_rate(&mut self, sample_rate: NonZeroU32);
        }
    }
}

/// Capture the actual pre-effect stereo input in bounded diagnostic storage.
pub fn capture_effect(
    inner: Box<dyn DeckEffect>,
    capacity_samples: usize,
) -> (Box<dyn DeckEffect>, TapProbe) {
    let (input, probe) = TapProbe::channel(capacity_samples);
    (Box::new(CapturedEffect { inner, input }), probe)
}

/// Replay static deck controls from actual pre-effect stereo PCM, then run the session limiter.
pub async fn pre_effect_reference(
    inputs: &[Audio],
    mix: DeckMixSettings,
    configure: impl Fn(&QueueControl<TestPools>) + Copy + Send + 'static,
) -> Audio {
    let first = inputs
        .first()
        .expect("effect reference needs actual inputs");
    let rate = NonZeroU32::new(first.sample_rate).expect("reference rate");
    let frames = first.samples.len() / 2;
    assert!(frames > 0 && frames.is_multiple_of(BLOCK));
    let mut sum = vec![0.0; frames * 2];
    for input in inputs {
        assert_eq!(input.channels, 2);
        assert_eq!(input.sample_rate, rate.get());
        assert_eq!(input.samples.len(), frames * 2);
        let output = render_reference(input, mix, configure).await;
        for (sum, sample) in sum.iter_mut().zip(output) {
            *sum += sample;
        }
    }
    let mut limiter = PeakLimiter::new(
        rate,
        rate,
        NonZeroUsize::new(2).expect("stereo"),
        LimiterConfig::default(),
        &pools(),
    )
    .expect("actual session limiter");
    let mut output = Vec::with_capacity(sum.len());
    for input in sum.chunks(BLOCK * 2) {
        let mut left: Vec<_> = input
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[0])
            .collect();
        let mut right: Vec<_> = input
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| frame[1])
            .collect();
        limiter.process_planar(&mut [&mut left, &mut right]);
        output.extend(
            left.into_iter()
                .zip(right)
                .flat_map(|(left, right)| [left, right]),
        );
    }
    Audio {
        samples: output,
        sample_rate: rate.get(),
        channels: 2,
    }
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(20), ctx = String)]
async fn render_reference(
    input: &Audio,
    mix: DeckMixSettings,
    configure: impl Fn(&QueueControl<TestPools>) + Copy + Send + 'static,
) -> Vec<f32> {
    let trace = usdt_trace::scope();
    let rate = NonZeroU32::new(input.sample_rate).expect("reference rate");
    let frames = input.samples.len() / 2;
    let latency = LimiterConfig::default().latency_frames(rate);
    let mut pcm = vec![0.0; PREROLL * 2];
    pcm.extend_from_slice(&input.samples);
    pcm.resize((PREROLL + frames + latency + BLOCK) * 2, 0.0);
    let source = PcmDeck::from_interleaved(AudioSpec::new(2, rate), &pcm);
    let player = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .block_on_underrun(true)
            .fx_units(2)
            .mix(mix)
            .output_block_frames(NonZeroU32::new(BLOCK as u32).expect("reference block"))
            .build(),
        rate.get(),
    )
    .await;
    let player = load_source(player, source.source()).await;
    let mut output = Vec::new();
    for _ in 0..PREROLL / BLOCK {
        hang_tick!("settle reference over silent preroll".to_owned());
        output.extend(player.render(BLOCK).await);
        hang_reset!();
    }
    player.with_queue(move |control| configure(control)).await;
    for _ in 0..frames / BLOCK + latency.div_ceil(BLOCK) {
        hang_tick!("reconstruct actual owner effect chain".to_owned());
        output.extend(player.render(BLOCK).await);
        hang_reset!();
    }
    assert_eq!(player.metrics().underruns(), 0);
    assert_eq!(player.metrics().decode_errors(), 0);
    assert_eq!(player.metrics().event_overflows(), 0);
    let worker = player.worker().clone();
    player.close().await;
    tokio::task::spawn_blocking(move || worker.shutdown_and_join())
        .await
        .expect("reference join task")
        .expect("reference scheduler and TLS teardown");
    let (events, overflowed) = usdt_trace::recorded();
    assert!(!overflowed, "reference observations must be complete");
    let limiter: Vec<_> = events
        .iter()
        .filter(|event| event.probe == "limiter_processed")
        .collect();
    assert!(
        !limiter.is_empty(),
        "recovery needs actual limiter observations"
    );
    assert!(
        limiter
            .iter()
            .all(|event| event.field("minimum_gain_bits") == Some(u64::from(1.0_f32.to_bits()))),
        "solo recovery requires actual unity limiter gain"
    );
    drop(trace);
    output[(PREROLL + latency) * 2..(PREROLL + latency + frames) * 2].to_vec()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use ::kithara::effects::delay::{
        DelayTime, Feedback, FeedbackDelay, FeedbackDelayConfig, FeedbackHighPass,
    };
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    fn delay() -> FeedbackDelay {
        FeedbackDelay::new(
            FeedbackDelayConfig::builder()
                .sample_rate(NonZeroU32::new(48_000).expect("test rate"))
                .capacity(NonZeroUsize::new(8).expect("prepared delay history"))
                .time(DelayTime::checked(1.0).expect("one-frame delay"))
                .feedback(Feedback::MIN)
                .high_pass(FeedbackHighPass::MIN)
                .build(),
            &pools(),
        )
        .expect("actual delay owner")
    }

    #[kithara::test]
    fn diagnostic_input_capture_preserves_the_actual_effect_output() {
        let mut reference = delay();
        let (mut captured, mut probe) = capture_effect(Box::new(delay()), 8);
        let input = [[0.25, -0.5, 0.75, -0.25], [-0.75, 0.5, -0.25, 0.125]];
        let mut expected = [[0.0; 4]; 2];
        let mut actual = [[0.0; 4]; 2];
        let [left, right] = &mut expected;
        reference.process([&input[0], &input[1]], [left, right]);
        let [left, right] = &mut actual;
        captured.process([&input[0], &input[1]], [left, right]);
        assert_eq!(actual, expected);
        assert_eq!(
            probe.drain(),
            input[0]
                .into_iter()
                .zip(input[1])
                .flat_map(|(left, right)| [left, right])
                .collect::<Vec<_>>()
        );
        assert_eq!(probe.drops(), 0);
    }

    #[kithara::test]
    fn diagnostic_input_loss_is_explicit_without_changing_the_effect() {
        let (mut captured, probe) = capture_effect(Box::new(delay()), 1);
        let mut actual = [[0.0; 4]; 2];
        let [left, right] = &mut actual;
        captured.process([&[0.25; 4], &[0.5; 4]], [left, right]);
        let mut expected = [[0.0; 4]; 2];
        let [left, right] = &mut expected;
        delay().process([&[0.25; 4], &[0.5; 4]], [left, right]);
        assert!(probe.drops() > 0);
        assert_eq!(actual, expected);
    }
}
