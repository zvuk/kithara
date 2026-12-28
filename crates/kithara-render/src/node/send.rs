use firewheel::{
    StreamInfo,
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcStreamCtx, ProcessStatus,
    },
};
use kithara_effects::{DeckEffect, FxParamChange};
use kithara_platform::sync::Mutex;
use kithara_test_utils::kithara;
use kithara_warp::RenderContext;

use crate::{
    bridge::FxSlotAddress,
    consts::MIN_STEREO,
    rt::{FxSlotStore, read_fx_slots, read_render_context},
};

/// One session FX slot's effect over the node input.
/// A rack slot's shared SEND returns only its wet signal.
/// A master slot passes on its processed full signal.
pub struct SendNode {
    effect: Mutex<Option<Box<dyn DeckEffect>>>,
    slot: FxSlotAddress,
}

impl SendNode {
    /// A node that runs `effect` for `slot`, prepared off the audio thread,
    /// for the session's lifetime.
    #[must_use]
    pub fn new(slot: FxSlotAddress, effect: Box<dyn DeckEffect>) -> Self {
        Self {
            effect: Mutex::new(Some(effect)),
            slot,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the send effect has already been taken")]
struct EffectTaken;

impl AudioNode for SendNode {
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _config: &Self::Configuration,
        cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        let mut effect = self
            .effect
            .lock()
            .take()
            .ok_or_else(|| NodeError(Box::new(EffectTaken)))?;
        effect.update_sample_rate(cx.stream_info.sample_rate);
        Ok(SendProcessor::with_slot(self.slot, effect))
    }

    fn info(&self, _config: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("FxSend")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::STEREO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

pub(crate) struct SendProcessor {
    delivered: Box<[Option<f64>]>,
    effect: Box<dyn DeckEffect>,
    seen_revision: u64,
    slot: FxSlotAddress,
    half_beat: Option<f64>,
}

impl SendProcessor {
    #[cfg(test)]
    fn new(effect: Box<dyn DeckEffect>) -> Self {
        Self::with_slot(FxSlotAddress::Rack(0), effect)
    }

    fn deliver_at(&mut self, store: &FxSlotStore, offset: usize) {
        for (index, last) in self.delivered.iter_mut().enumerate() {
            if let Some(value) = store.value_at(self.slot, index, offset)
                && Some(value.to_bits()) != last.map(f64::to_bits)
            {
                self.effect.set(FxParamChange { index, value });
                *last = Some(value);
            }
        }
    }

    /// Run the effect on `inputs` into `outputs`, unless the inputs are
    /// `silent` and the effect holds no tail; answers whether it ran.
    pub(crate) fn run(
        &mut self,
        silent: bool,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        frames: usize,
    ) -> bool {
        if silent && self.effect.tail_exhausted() {
            return false;
        }
        let ([left, right, ..], [wet_left, wet_right, ..]) = (inputs, outputs) else {
            return false;
        };
        self.effect.process(
            [&left[..frames], &right[..frames]],
            [&mut wet_left[..frames], &mut wet_right[..frames]],
        );
        true
    }

    fn run_with_store(
        &mut self,
        store: &FxSlotStore,
        context: Option<RenderContext<'_>>,
        silent: bool,
        (inputs, outputs): (&[&[f32]], &mut [&mut [f32]]),
        frames: usize,
    ) -> bool {
        let target_revision = store.slot_revision(self.slot);
        let changed = store.has_block_changes() || self.seen_revision != target_revision;
        if frames == 0 {
            if changed {
                self.deliver_at(store, 0);
                self.seen_revision = target_revision;
            }
            return false;
        }
        let mut last = self.half_beat;
        let mut tempos = context
            .into_iter()
            .flat_map(|block| {
                let start = i64::from(block.output_frames().start);
                block.tempos().iter().map(move |anchor| {
                    let offset = i64::from(anchor.frame()).saturating_sub(start);
                    (offset.max(0), 0.5 / anchor.target_beats_per_second())
                })
            })
            .filter_map(|(offset, seconds)| {
                let offset = usize::try_from(offset).ok()?;
                if offset >= frames || !(0.03..=30.0).contains(&seconds) || last == Some(seconds) {
                    return None;
                }
                last = Some(seconds);
                Some((offset, seconds))
            })
            .peekable();
        let mut next_edit = if changed { 0 } else { frames };
        let mut cursor = 0;
        let mut ran = false;
        while cursor < frames {
            if cursor == next_edit {
                self.deliver_at(store, cursor);
                next_edit = store.next_slot_change_offset(self.slot, cursor, frames);
            }
            while let Some((_, seconds)) = tempos.next_if(|&(offset, _)| offset == cursor) {
                self.effect.set_half_beat(seconds);
                self.half_beat = Some(seconds);
            }
            let end = tempos
                .peek()
                .map_or(next_edit, |&(offset, _)| offset.min(next_edit));
            if cursor == 0 && end == frames {
                self.seen_revision = target_revision;
                return self.run(silent, inputs, outputs, frames);
            }
            let ([left, right, ..], [wet_left, wet_right, ..]) = (inputs, &mut *outputs) else {
                self.deliver_at(store, frames - 1);
                break;
            };
            if !silent || !self.effect.tail_exhausted() {
                if !ran && cursor > 0 {
                    wet_left[..cursor].fill(0.0);
                    wet_right[..cursor].fill(0.0);
                }
                self.effect.process(
                    [&left[cursor..end], &right[cursor..end]],
                    [&mut wet_left[cursor..end], &mut wet_right[cursor..end]],
                );
                ran = true;
            } else if ran {
                wet_left[cursor..end].fill(0.0);
                wet_right[cursor..end].fill(0.0);
            }
            cursor = end;
        }
        self.seen_revision = target_revision;
        ran
    }

    fn with_slot(slot: FxSlotAddress, effect: Box<dyn DeckEffect>) -> Self {
        let delivered = vec![None; effect.parameters().len()].into_boxed_slice();
        Self {
            delivered,
            effect,
            slot,
            half_beat: None,
            seen_revision: 0,
        }
    }
}

impl AudioNodeProcessor for SendProcessor {
    fn new_stream(&mut self, info: &StreamInfo, _context: &mut ProcStreamCtx) {
        self.effect.update_sample_rate(info.sample_rate);
    }

    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let silent = info.in_silence_mask.all_channels_silent(MIN_STEREO);
        let io = (buffers.inputs, buffers.outputs);
        let ran = match read_fx_slots(&extra.store) {
            Some(s) => {
                let context = matches!(self.slot, FxSlotAddress::Master(_))
                    .then(|| read_render_context(&extra.store, info).ok())
                    .flatten();
                self.run_with_store(s, context, silent, io, info.frames)
            }
            None => self.run(silent, io.0, io.1, info.frames),
        };
        if ran {
            ProcessStatus::OutputsModified
        } else {
            ProcessStatus::ClearAllOutputs
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroUsize};

    use firewheel::{ActivateInfo, FirewheelConfig, FirewheelContext};
    use kithara_effects::{
        FxParamChange, FxParamDescriptor,
        chorus::ChorusConfig,
        delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
        phaser::PhaserConfig,
        reverb::ReverbConfig,
    };
    use kithara_platform::sync::Arc;

    use super::*;
    use crate::rt::test_effects::{Scaled, feedback_delay, heard, prepare};

    mod consts {
        pub(super) const FRAMES: usize = 64;
    }

    /// Its wet signal is its input `line.len()` frames late; it counts its
    /// calls and records each sample rate it is tuned to.
    struct Echo {
        line: Vec<f32>,
        cursor: usize,
        calls: Arc<Mutex<usize>>,
        rates: Arc<Mutex<Vec<u32>>>,
    }

    impl Echo {
        fn boxed(
            delay: usize,
            calls: &Arc<Mutex<usize>>,
            rates: &Arc<Mutex<Vec<u32>>>,
        ) -> Box<dyn DeckEffect> {
            Box::new(Self {
                line: vec![0.0; delay],
                cursor: 0,
                calls: Arc::clone(calls),
                rates: Arc::clone(rates),
            })
        }
    }

    impl DeckEffect for Echo {
        fn parameters(&self) -> &[FxParamDescriptor] {
            &[]
        }

        fn process(&mut self, [left, right]: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            *self.calls.lock() += 1;
            let [wet_left, wet_right] = wet;
            for frame in 0..left.len() {
                let late = std::mem::replace(&mut self.line[self.cursor], left[frame]);
                self.cursor = (self.cursor + 1) % self.line.len();
                wet_left[frame] = late;
                wet_right[frame] = late + right[frame] - left[frame];
            }
        }

        fn reset(&mut self) {
            self.line.fill(0.0);
        }

        fn set(&mut self, _: FxParamChange) {}

        fn tail_exhausted(&self) -> bool {
            self.line.iter().all(|sample| *sample == 0.0)
        }

        fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
            self.rates.lock().push(sample_rate.get());
        }
    }

    /// One pass of `effect` over `input` on both channels as the send feeds it;
    /// answers the left wet signal.
    fn predict(effect: &mut dyn DeckEffect, input: &[f32]) -> Vec<f32> {
        let mut wet = [vec![0.0; input.len()], vec![0.0; input.len()]];
        let [left, right] = &mut wet;
        effect.process([input, input], [&mut left[..], &mut right[..]]);
        wet[0].clone()
    }

    /// One pass of `processor` over `input` on both channels; answers the
    /// left wet signal, or `None` when the effect did not run.
    fn run(processor: &mut SendProcessor, input: &[f32]) -> Option<Vec<f32>> {
        let silent = input.iter().all(|sample| *sample == 0.0);
        let mut wet = [vec![0.0; input.len()], vec![0.0; input.len()]];
        let [left, right] = &mut wet;
        processor
            .run(
                silent,
                &[input, input],
                &mut [&mut left[..], &mut right[..]],
                input.len(),
            )
            .then(|| wet[0].clone())
    }

    fn context(
        frames: std::ops::Range<i64>,
        anchors: &[kithara_sync::SessionAnchor],
    ) -> RenderContext<'_> {
        use kithara_signal::{OutputContext, SessionEpoch, SessionFrame};

        let output = OutputContext::new(
            SessionFrame::new(frames.start)..SessionFrame::new(frames.end),
            NonZeroU32::new(44_100).unwrap(),
            SessionEpoch::new(0),
            None,
        )
        .unwrap();
        RenderContext::new(output, anchors).unwrap()
    }

    fn anchor(frame: i64, bpm: f64) -> kithara_sync::SessionAnchor {
        use kithara_signal::SessionFrame;
        use kithara_sync::{SessionAnchor, SessionBeat};

        SessionAnchor::new(
            SessionFrame::new(frame),
            SessionBeat::new(0.0).unwrap(),
            bpm / 60.0,
            NonZeroU32::new(44_100).unwrap(),
        )
        .unwrap()
    }

    fn run_block(
        processor: &mut SendProcessor,
        store: &FxSlotStore,
        input: &[f32],
        timing: Option<RenderContext<'_>>,
    ) -> Vec<f32> {
        let mut left = vec![0.0; input.len()];
        let mut right = left.clone();
        assert!(processor.run_with_store(
            store,
            timing,
            false,
            (&[input, input], &mut [&mut left, &mut right]),
            input.len()
        ));
        assert_eq!(left, right);
        left
    }

    #[kithara::test]
    #[case::tempo_alone(false)]
    #[case::coincident_amount(true)]
    fn master_timing_splits_the_original_block(#[case] edit: bool) {
        use kithara_command::{Batch, When};
        use kithara_effects::{
            FxSlot,
            glue_compressor::{Amount, GlueCompressorConfig},
        };

        use crate::bridge::{DeckProtocol, FxCellChange, FxRackSnapshot};

        const CHANGE: usize = 173;
        const BLOCK: usize = 1024;
        let config = GlueCompressorConfig::builder().amount(Amount::MAX).build();
        let params = <GlueCompressorConfig as FxSlot<()>>::parameters(&config);
        let schema = FxRackSnapshot::new([], [(params, None)]);
        let mut store = FxSlotStore::new(&schema, 1);
        let slot = FxSlotAddress::Master(0);
        let mut processor = SendProcessor::with_slot(slot, prepare(&config));
        let mut reference = prepare(&config);

        let loud = [1.0; 22_050];
        assert_eq!(
            run_block(&mut processor, &store, &loud, None),
            predict(&mut *reference, &loud)
        );
        store.begin_block();
        let mut probe = [0.1; BLOCK];
        let anchors = [
            anchor(900, 150.0),
            anchor(1173, 100.0),
            anchor(1500, 125.0),
            anchor(2024, 60.0),
        ];
        let block = context(1000..2024, &anchors);
        let revision = store.slot_revision(slot);
        reference.set_half_beat(0.20);
        let mut expected = predict(&mut *reference, &probe[..CHANGE]);
        if edit {
            probe[CHANGE..].fill(0.95);
            let cfg = kithara_command::ChannelConfig::builder().build();
            let seq = kithara_command::channel::<DeckProtocol>(cfg)
                .0
                .send(
                    When::Next,
                    Batch {
                        basis: Vec::new(),
                        commands: Vec::new(),
                    },
                )
                .expect("batch");
            store.record_change(CHANGE, seq, FxCellChange::new(slot, 0, 0.0));
            reference.set(FxParamChange {
                index: 0,
                value: 0.0,
            });
        }
        reference.set_half_beat(0.30);
        expected.extend(predict(&mut *reference, &probe[CHANGE..500]));
        reference.set_half_beat(0.24);
        expected.extend(predict(&mut *reference, &probe[500..]));
        assert_eq!(
            run_block(&mut processor, &store, &probe, Some(block.clone())),
            expected
        );
        assert_eq!(processor.half_beat, Some(0.24));
        if !edit {
            assert_eq!(store.slot_revision(slot), revision);
            let mut split = SendProcessor::with_slot(slot, prepare(&config));
            let _ = run_block(&mut split, &store, &loud, None);
            let mut actual = Vec::new();
            for range in [0..100, 100..CHANGE, CHANGE..400, 400..500, 500..BLOCK] {
                let timing = block.for_output_range(range.clone()).unwrap();
                actual.extend(run_block(&mut split, &store, &probe[range], Some(timing)));
            }
            assert_eq!(actual, expected);
        }
    }

    #[kithara::test]
    fn master_edits_during_a_fade_retain_tempo_across_missing_blocks() {
        use kithara_command::{Batch, When};
        use kithara_effects::{FxSlot, Switch, glue_compressor::GlueCompressorConfig};

        use crate::bridge::{DeckProtocol, FxCellChange, FxRackSnapshot};

        let config = Switch::new(GlueCompressorConfig::default());
        let params = <Switch<GlueCompressorConfig> as FxSlot<()>>::parameters(&config);
        let schema = FxRackSnapshot::new([], [(params, None)]);
        let mut store = FxSlotStore::new(&schema, 2);
        let slot = FxSlotAddress::Master(0);
        let mut processor = SendProcessor::with_slot(slot, prepare(&config));
        let mut reference = prepare(&config);
        let cfg = kithara_command::ChannelConfig::builder().build();
        let seq = kithara_command::channel::<DeckProtocol>(cfg)
            .0
            .send(
                When::Next,
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            )
            .unwrap();
        assert!(!processor.run_with_store(
            &store,
            Some(context(0..0, &[anchor(0, 100.0)])),
            false,
            (&[], &mut []),
            0
        ));
        assert_eq!(processor.half_beat, None);
        store.begin_block();
        store.record_change(30, seq, FxCellChange::new(slot, 1, 1.0));
        store.record_change(173, seq, FxCellChange::new(slot, 0, 1.0));
        let mut expected = predict(&mut *reference, &[1.0; 30]);
        reference.set(FxParamChange {
            index: 1,
            value: 1.0,
        });
        expected.extend(predict(&mut *reference, &[1.0; 143]));
        reference.set(FxParamChange {
            index: 0,
            value: 1.0,
        });
        reference.set_half_beat(0.2);
        expected.extend(predict(&mut *reference, &[1.0; 851]));
        assert_eq!(
            run_block(
                &mut processor,
                &store,
                &[1.0; 1024],
                Some(context(0..1024, &[anchor(0, 120.0), anchor(173, 150.0)]))
            ),
            expected
        );
        store.begin_block();
        assert_eq!(
            run_block(&mut processor, &store, &[0.1; 1024], None),
            predict(&mut *reference, &[0.1; 1024])
        );
    }

    #[kithara::test]
    fn the_send_returns_its_wet_signal_alone_and_rings_out_after_its_inputs_close() {
        const DELAY: usize = 10;
        let calls = Arc::new(Mutex::new(0));
        let mut processor = SendProcessor::new(Echo::boxed(
            DELAY,
            &calls,
            &Arc::new(Mutex::new(Vec::new())),
        ));
        let mut impulse = vec![0.0; consts::FRAMES];
        impulse[0] = 1.0;
        let wet = run(&mut processor, &impulse[..4]).expect("a fed send runs");
        assert_eq!(wet, [0.0; 4], "no dry copy of the input returns");
        let silence = [0.0; consts::FRAMES];
        let tail = run(&mut processor, &silence[..DELAY]).expect("the tail rings on");
        assert_eq!(
            tail[DELAY - 4],
            1.0,
            "the echo returns with the inputs closed"
        );
        assert!(
            run(&mut processor, &silence).is_none(),
            "a spent tail with silent inputs does not run"
        );
        assert_eq!(*calls.lock(), 2, "the idle send never calls its effect");
    }

    #[kithara::test]
    fn a_gate_closed_during_the_filter_ringing_keeps_the_retained_response() {
        const DELAY: usize = 64;
        const REPEATS: usize = 4;
        let config = FeedbackDelayConfig::builder()
            .capacity(NonZeroUsize::new(128).expect("capacity"))
            .time(
                DelayTime::checked(f64::from(u16::try_from(DELAY).expect("delay frames")))
                    .expect("a delay time"),
            )
            .feedback(Feedback::checked(0.5).expect("a feedback"))
            .high_pass(FeedbackHighPass::MAX)
            .build()
            .expect("initial delay fits its capacity");
        let mut processor = SendProcessor::new(prepare(&config));
        let mut reference = prepare(&config);
        let mut open = vec![0.0; DELAY * 2];
        open[0] = 1.0;
        let excited = run(&mut processor, &open).expect("the excited send runs");
        assert!(
            excited[..DELAY].iter().all(|sample| *sample == 0.0),
            "nothing returns before the first echo"
        );
        assert_eq!(
            excited[DELAY], 1.0,
            "the first echo is the raw impulse, before the high-pass"
        );
        assert!(
            excited[DELAY + 1..].iter().all(|sample| *sample == 0.0),
            "the first echo is one raw sample; the high-pass sits on later repeats"
        );
        assert_eq!(
            excited
                .iter()
                .map(|sample| sample.to_bits())
                .collect::<Vec<_>>(),
            predict(reference.as_mut(), &open)
                .iter()
                .map(|sample| sample.to_bits())
                .collect::<Vec<_>>(),
            "the open gate returns the reference response"
        );
        let silence = vec![0.0; DELAY];
        let mut peak = 1.0;
        for repeat in 1..=REPEATS {
            let wet = run(&mut processor, &silence).expect("the closed send keeps its tail");
            assert_eq!(
                wet.iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                predict(reference.as_mut(), &silence)
                    .iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                "repeat {repeat}: the closed gate keeps the reference response"
            );
            if repeat == 1 {
                assert!(
                    wet[1..].iter().any(|sample| *sample != 0.0),
                    "the high-pass rings beyond the single impulse sample"
                );
                assert!(
                    wet.iter().any(|sample| *sample < 0.0),
                    "the high-pass ringing undershoots zero"
                );
            }
            let next = wet.iter().map(|sample| sample.abs()).fold(0.0, f32::max);
            assert!(
                next > 0.0,
                "repeat {repeat} still rings after the raw inputs close"
            );
            assert!(
                next < peak,
                "repeat {repeat} peaks at {next}, under the previous peak {peak}"
            );
            peak = next;
        }
        let drain = vec![0.0; 4_096];
        let mut spent = false;
        for _ in 0..16 {
            if run(&mut processor, &drain).is_none() {
                spent = true;
                break;
            }
        }
        assert!(spent, "the feedback tail ends");
        assert!(
            run(&mut processor, &drain).is_none(),
            "the spent feedback tail does not run again"
        );
    }

    #[kithara::test]
    fn an_idle_send_never_calls_its_effect() {
        let heard = heard();
        let mut processor = SendProcessor::new(Scaled::boxed(1.0, &heard));
        assert!(run(&mut processor, &[0.0; consts::FRAMES]).is_none());
        assert!(heard.lock().is_empty());
    }

    /// The sends of two decks summed as the graph sums them.
    fn deck_sends(frame: usize, a: f32, b: f32) -> f32 {
        let signal = |frame: usize, rate: f32| {
            (f32::from(u16::try_from(frame % 97).expect("small")) * rate).sin()
        };
        signal(frame, 0.11) * a + signal(frame, 0.37) * b
    }

    #[kithara::test]
    #[case::echo(Echo::boxed(31, &Arc::new(Mutex::new(0)), &Arc::new(Mutex::new(Vec::new()))), Echo::boxed(31, &Arc::new(Mutex::new(0)), &Arc::new(Mutex::new(Vec::new()))))]
    #[case::feedback_delay(feedback_delay(31, 0.5), feedback_delay(31, 0.5))]
    #[case::reverb(prepare(&ReverbConfig::default()), prepare(&ReverbConfig::default()))]
    #[case::chorus(prepare(&ChorusConfig::default()), prepare(&ChorusConfig::default()))]
    #[case::phaser(prepare(&PhaserConfig::default()), prepare(&PhaserConfig::default()))]
    fn one_deck_switching_away_keeps_the_shared_history(
        #[case] effect: Box<dyn DeckEffect>,
        #[case] mut reference: Box<dyn DeckEffect>,
    ) {
        const BLOCKS: usize = 128;
        let mut processor = SendProcessor::new(effect);
        let mut heard = Vec::new();
        for block in 0..BLOCKS {
            // Deck A sends at 0.8 for half the blocks, then leaves; B stays at 0.4.
            let a = if block < BLOCKS / 2 { 0.8 } else { 0.0 };
            let input: Vec<f32> = (0..consts::FRAMES)
                .map(|frame| deck_sends(block * consts::FRAMES + frame, a, 0.4))
                .collect();
            let wet = run(&mut processor, &input).expect("B keeps the send fed");
            let mut expected = [vec![0.0; consts::FRAMES], vec![0.0; consts::FRAMES]];
            let [left, right] = &mut expected;
            reference.process([&input, &input], [&mut left[..], &mut right[..]]);
            assert_eq!(
                wet.iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                expected[0]
                    .iter()
                    .map(|sample| sample.to_bits())
                    .collect::<Vec<_>>(),
                "block {block}: one uninterrupted history"
            );
            heard.extend(wet);
        }
        assert!(
            heard[BLOCKS / 2 * consts::FRAMES..]
                .iter()
                .any(|sample| *sample != 0.0),
            "B goes on sounding through the shared effect"
        );
    }

    #[kithara::test]
    fn the_send_effect_runs_at_the_stream_rate() {
        let rates = Arc::new(Mutex::new(Vec::new()));
        let node = SendNode::new(
            FxSlotAddress::Rack(0),
            Echo::boxed(4, &Arc::new(Mutex::new(0)), &rates),
        );
        let mut graph = FirewheelContext::new(FirewheelConfig::default());
        let node = graph.add_node(node, None).expect("a send node");
        assert_eq!(
            graph
                .node_channel_config(node)
                .map(|config| (config.num_inputs, config.num_outputs)),
            Some((ChannelCount::STEREO, ChannelCount::STEREO))
        );
        graph
            .connect(node, graph.graph_out_node_id(), &[(0, 0), (1, 1)], false)
            .expect("a wet return");
        let processor = graph
            .activate(ActivateInfo {
                sample_rate: NonZeroU32::new(96_000).expect("rate"),
                max_block_frames: NonZeroU32::new(128).expect("block"),
                num_stream_in_channels: 0,
                num_stream_out_channels: 2,
                input_to_output_latency_seconds: 0.0,
            })
            .expect("a compiled graph");
        assert_eq!(*rates.lock(), [96_000]);
        drop(processor);
    }
}
