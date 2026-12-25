use std::num::{NonZeroU32, NonZeroUsize};

use kithara_command::{Outcome, Seq, When};
use kithara_platform::sync::Arc;
use kithara_sampler::{
    Clip, Command, Control, RenderReport, Sampler, SamplerConfig, SlotId, Voices, sampler,
};
use kithara_signal::{
    AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame,
};
use kithara_test_utils::bufpool::pools;

pub(crate) const RATE: u32 = 48_000;
pub(crate) const RAMP: [f32; 8] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];

pub(crate) fn hz(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("invariant: non-zero rate")
}

pub(crate) fn count(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("invariant: non-zero count")
}

pub(crate) fn mono_pcm(samples: &[f32], rate: NonZeroU32) -> Arc<PlanarBuffer> {
    let (spec, len) = (AudioSpec::mono(rate), FrameCount::new(samples.len()));
    let mut pcm = PlanarBuffer::new(&pools(), spec, len).expect("invariant: pool");
    pcm.channel_mut(0)
        .expect("invariant: mono")
        .copy_from_slice(samples);
    Arc::new(pcm)
}

pub(crate) fn mono_clip(samples: &[f32], rate: NonZeroU32) -> Clip {
    Clip::try_new(mono_pcm(samples, rate)).expect("invariant: PCM")
}

pub(crate) fn output(epoch: u64, start: i64, frames: usize) -> OutputContext {
    let end = start + i64::try_from(frames).expect("invariant: block");
    let span = SessionFrame::new(start)..SessionFrame::new(end);
    OutputContext::new(span, hz(RATE), SessionEpoch::new(epoch), None).expect("invariant: range")
}

pub(crate) fn config(voices: usize, commands: usize, horizon: usize) -> SamplerConfig {
    let b = SamplerConfig::builder()
        .voices(count(voices))
        .slots(count(2));
    b.commands(count(commands)).horizon(count(horizon)).build()
}

pub(crate) struct Rig {
    pub(crate) control: Control,
    pub(crate) sampler: Sampler,
    pub(crate) clip: Clip,
    pub(crate) last_report: RenderReport,
    applied: OutputContext,
    epoch: u64,
}

impl Rig {
    pub(crate) fn new(config: SamplerConfig) -> Self {
        Self::with_clip(config, mono_clip(&RAMP, hz(RATE)))
    }

    pub(crate) fn with_clip(config: SamplerConfig, clip: Clip) -> Self {
        let (mut control, sampler) = sampler(config);
        let (applied, frames) = (output(0, 0, 0), clip.pcm().frames().get());
        let (mid_end, bind) = (frames.min(6), |s, b| Command::Bind {
            slot: SlotId(s),
            backing: Some(b),
        });
        let mid_start = mid_end.min(2).min(mid_end.saturating_sub(1));
        let whole = clip.slice(0..frames).expect("invariant: whole").into();
        let mid = clip
            .slice(mid_start..mid_end)
            .expect("invariant: mid")
            .into();
        control
            .submit(&applied, When::Next, vec![bind(0, whole), bind(1, mid)])
            .expect("invariant: bind");
        Self {
            control,
            sampler,
            clip,
            last_report: RenderReport::default(),
            applied,
            epoch: 0,
        }
    }

    pub(crate) const fn applied(&self) -> &OutputContext {
        &self.applied
    }

    pub(crate) fn at(&mut self, frame: i64, commands: Vec<Command>) -> Seq {
        self.control
            .submit(&self.applied, When::At(SessionFrame::new(frame)), commands)
            .expect("invariant: at")
    }

    pub(crate) fn next(&mut self, commands: Vec<Command>) -> Seq {
        self.control
            .submit(&self.applied, When::Next, commands)
            .expect("invariant: next")
    }

    pub(crate) fn set_epoch(&mut self, epoch: u64) {
        self.epoch = epoch;
    }

    pub(crate) fn render(&mut self, frames: usize) -> Vec<f32> {
        let block = output(self.epoch, self.applied.output_frames().end.into(), frames);
        let mut out = vec![f32::NAN; frames];
        self.last_report = self
            .sampler
            .render(&block, &mut [out.as_mut_slice()])
            .expect("invariant: render");
        self.applied = block;
        out
    }

    pub(crate) fn render_blocks(&mut self, sizes: &[usize]) -> Vec<f32> {
        sizes.iter().flat_map(|&n| self.render(n)).collect()
    }

    pub(crate) fn outcomes(&mut self) -> Vec<(Seq, Outcome<Voices>)> {
        self.control
            .receipts()
            .filter(|r| r.seq().get() > 1)
            .map(|r| {
                let seq = r.seq();
                let (outcome, _): (Outcome<Voices>, kithara_command::Batch<Voices>) = r.into();
                (seq, outcome)
            })
            .collect()
    }
}

pub(crate) fn applied_at(frame: i64) -> Outcome<Voices> {
    Outcome::Applied {
        at: SessionFrame::new(frame),
        data: (),
    }
}

pub(crate) fn bits(pcm: &[f32]) -> Vec<u32> {
    pcm.iter().map(|sample| sample.to_bits()).collect()
}
