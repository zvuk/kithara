#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

use std::{hint::black_box, num::NonZeroU32, process};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara::{
    platform::{sync::Arc, time::Duration},
    signal::{AudioSpec, FrameCount, OutputContext, PlanarBuffer, SessionEpoch, SessionFrame},
};
use kithara_command::{Batch, Outcome, When};
use kithara_dsp::filter::{Response, Type};
use kithara_sampler::{
    Adsr, Clip, Command, Control, DfdSlice, Direction, Lfo, LfoWave, ModRoute, ModSource,
    ModTarget, Sampler, SamplerConfig, SlotId, Start, VoiceFilter, Voices, ZeroRateMode, sampler,
};
use kithara_test_utils::{bufpool::pools, kithara};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

fn output(start: i64, frames: usize) -> OutputContext {
    let end = start + i64::try_from(frames).expect("block");
    let rate = NonZeroU32::new(48_000).expect("rate");
    let span = SessionFrame::new(start)..SessionFrame::new(end);
    OutputContext::new(span, rate, SessionEpoch::new(0), None).expect("range")
}

fn stereo_pcm(frames: usize) -> Arc<PlanarBuffer> {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
    let mut pcm = PlanarBuffer::new(&pools(), spec, FrameCount::new(frames)).expect("pcm");
    pcm.as_samples_mut().fill(0.25);
    Arc::new(pcm)
}

struct Probe {
    control: Control,
    sampler: Sampler,
    applied: OutputContext,
    underruns: usize,
}

impl Probe {
    fn new() -> Self {
        let cfg = SamplerConfig::builder()
            .max_drone_voices(2)
            .dfd_streams(2)
            .build();
        let (control, sampler) = sampler(cfg);
        Self {
            control,
            sampler,
            applied: output(0, 0),
            underruns: 0,
        }
    }

    #[kithara::rtsan_forbid_blocking]
    fn checked<T: FnOnce()>(&mut self, extra: T) -> bool {
        let block = output(i64::from(self.applied.output_frames().end), 128);
        let (mut left, mut right) = ([0.0; 128], [0.0; 128]);
        let report = assert_no_alloc(|| {
            let report = self
                .sampler
                .render(&block, &mut [left.as_mut_slice(), right.as_mut_slice()])
                .expect("render");
            extra();
            report
        });
        self.underruns = report.tail_underruns();
        self.applied = block;
        left.iter().chain(&right).all(|sample| *sample == 0.0)
    }

    fn step(&mut self, commands: Vec<Command>, audible: bool) -> bool {
        self.control
            .submit(&self.applied, When::Next, commands)
            .expect("submit");
        assert_eq!(audible, !self.checked(|| {}));
        let mut released = false;
        for receipt in self.control.receipts() {
            let (outcome, batch): (Outcome<Voices>, Batch<Voices>) = receipt.into();
            assert!(matches!(outcome, Outcome::Applied { .. }));
            released |= batch
                .commands
                .iter()
                .any(|c| matches!(c, Command::Bind { backing, .. } if backing.is_some()));
        }
        released
    }
}

fn child_control(free: bool) {
    let mut probe = Probe::new();
    let clip = free.then(|| Clip::try_new(stereo_pcm(4096)).expect("clip"));
    probe.checked(|| match free {
        true => drop(clip),
        false => drop(black_box(Vec::<f32>::with_capacity(64))),
    });
}

fn spawn_abort(test: &str, variable: &str) {
    let exe = std::env::current_exe().expect("control executable");
    let output = process::Command::new(exe)
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(variable, "1")
        .output()
        .expect("control");
    assert!(!output.status.success());
}

#[kithara::test]
fn resident_sampler_callback_starts_mixes_stops_ends_and_retires_without_allocation() {
    let bind = |s, backing| Command::Bind {
        slot: SlotId(s),
        backing,
    };
    let st = |v, s| Start::new(v, SlotId(s));
    let (clip, head) = (
        Clip::try_new(stereo_pcm(4096)).expect("clip"),
        Clip::try_new(stereo_pcm(128)).expect("head"),
    );
    let dfd = DfdSlice::try_new(head.clone(), 0, 4096, None).expect("dfd");
    let mut p = Probe::new();
    let b0 = bind(0, Some(clip.slice(0..4096).expect("whole").into()));
    let b1 = bind(1, Some(clip.slice(0..32).expect("short").into()));
    drop(p.step(vec![b0, b1, bind(2, Some(dfd.into()))], false));
    let (voice, env, drone) = (p.control.voice(), p.control.voice(), p.control.voice());
    let ms = Duration::from_millis;
    let ab = Adsr::builder().attack(ms(1)).decay(ms(1));
    let adsr = ab.sustain(0.6).release(ms(4)).build();
    let r0 = ModRoute::new(ModSource::Lfo, ModTarget::PitchOctaves, 0.05);
    let r1 = ModRoute::new(ModSource::Lfo, ModTarget::FilterCutoffOctaves, 0.25);
    let hp = VoiceFilter::biquad(Type::HighPass, 600.0, 0.707);
    let lp = VoiceFilter::svf(Response::LowPass, 1200.0, 0.8);
    let lfo = Lfo::new(LfoWave::Sine, 6.0);
    let (v1, v2, v3) = (p.control.voice(), p.control.voice(), p.control.voice());
    let (v4, v5, v6) = (p.control.voice(), p.control.voice(), p.control.voice());
    let v7 = p.control.voice();
    let mod_s = st(v5, 0).with_filter(lp).with_lfo(lfo);
    let dr_s = st(drone, 0).with_zero_rate(ZeroRateMode::DronePad);
    let starts = vec![
        st(voice, 0),
        st(v1, 0).with_direction(Direction::Reverse),
        st(v2, 0).with_span(0..64),
        st(v3, 0).with_rate(1.5),
        st(v4, 1),
        st(env, 0).with_adsr(adsr),
        mod_s.with_routes(vec![r0, r1]),
        st(v6, 0).with_filter(hp),
        dr_s.with_rate(0.0),
        st(v7, 2),
    ];
    drop(p.step(starts.into_iter().map(Command::Start).collect(), true));
    let (gain, position) = (Command::Gain { voice, gain: 0.5 }, 32.0);
    let scrub = Command::Scrub {
        voice: drone,
        position,
    };
    drop(p.step(
        vec![gain, Command::Stop(voice), Command::Release(env), scrub],
        true,
    ));
    assert!(p.underruns > 0);
    drop((clip, head));
    assert!(p.step(vec![bind(0, None), bind(1, None), bind(2, None)], false));
    drop(p.control.reclaim_dfd());
}

#[kithara::test(native, flash(false), timeout(Long))]
fn resident_sampler_negative_controls_abort() {
    const TEST: &str = "resident_sampler_negative_controls_abort";
    if std::env::var_os("KITHARA_RESIDENT_SAMPLER_ALLOC_CONTROL").is_some() {
        return child_control(false);
    }
    if std::env::var_os("KITHARA_RESIDENT_SAMPLER_FREE_CONTROL").is_some() {
        return child_control(true);
    }
    spawn_abort(TEST, "KITHARA_RESIDENT_SAMPLER_ALLOC_CONTROL");
    spawn_abort(TEST, "KITHARA_RESIDENT_SAMPLER_FREE_CONTROL");
}
