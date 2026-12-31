use std::f32::consts::TAU;

use kithara_test_macros as kithara;

use crate::signal::{Wave, wav_from_fn};

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream")]
#[case::solo(1.0)]
#[case::master(consts::MASTER_GAIN)]
#[case::silent(0.0)]
fn pop_backbeat(gain: f32) -> Vec<u8> {
    let mut pcm = vec![[0.0_f32; 2]; consts::BACKBEAT_PERIOD * consts::WINDOW_BEATS];
    for beat in (1..consts::WINDOW_BEATS).step_by(consts::BACKBEAT_STEP) {
        let start = beat * consts::BACKBEAT_PERIOD;
        for (frame, i) in pcm[start..].iter_mut().zip(0..consts::PULSE_FRAMES) {
            let time = f32::from(i) / consts::BACKBEAT_RATE;
            let sample: f32 = consts::PULSE_HZ
                .into_iter()
                .map(|hz| {
                    (time * hz * TAU).cos()
                        * (-consts::PULSE_DECAY * time).exp()
                        * consts::PULSE_GAIN
                })
                .sum();
            frame.fill(sample * gain);
        }
    }
    pcm.into_iter()
        .flatten()
        .flat_map(f32::to_le_bytes)
        .collect()
}

mod consts {
    pub(super) const WINDOW_BEATS: usize = 16;
    pub(super) const BACKBEAT_STEP: usize = 2;
    pub(super) const BACKBEAT_RATE: f32 = 48_000.0;
    pub(super) const BACKBEAT_PERIOD: usize = 24_000;
    pub(super) const PULSE_FRAMES: u16 = 1_920;
    pub(super) const PULSE_HZ: [f32; 4] = [780.0, 1510.0, 2190.0, 3010.0];
    pub(super) const PULSE_DECAY: f32 = 90.0;
    pub(super) const PULSE_GAIN: f32 = 0.12;
    pub(super) const MASTER_GAIN: f32 = 2.0;
    pub(super) const DRUM_BARS: std::ops::Range<usize> = 4..12;
    pub(super) const MINUTE_FRAMES: u32 = 60 * SAMPLE_RATE;
    pub(super) const SLOW_BPM: u32 = 80;
    pub(super) const KICKLESS_BPM: u32 = 100;
    pub(super) const UNITY_BPM: u32 = 120;
    pub(super) const SYNCOPATED_BPM: u32 = 125;
    pub(super) const FAST_BPM: u32 = 150;
    pub(super) const BARS: usize = 16;
    pub(super) const BEATS_PER_BAR: usize = 4;
    pub(super) const CHANNELS: u16 = 1;
    pub(super) const HAT_BURST: usize = 661;
    pub(super) const HAT_HZ: f64 = 8_000.0;
    pub(super) const KICK_BURST: usize = 1_764;
    pub(super) const KICK_HZ: f64 = 55.0;
    pub(super) const SAMPLE_RATE: u32 = 44_100;
    pub(super) const SNARE_BURST: usize = 1_323;
    pub(super) const SNARE_HZ: f64 = 1_800.0;
    pub(super) const TONE_HZ: f64 = 220.0;
    pub(super) const TONE_PEAK: i16 = 4_000;
}

#[derive(Clone, Copy)]
enum Class {
    Backbeat,
    Dance,
    Halftime,
    Kickless,
    Syncopated,
}

struct Kit {
    beat: usize,
    class: Class,
    downbeat: Wave,
    hat: Wave,
    kick: Wave,
    offbeat: Wave,
    snare: Wave,
    snare_bar: Wave,
    tone: Wave,
}

#[kithara::asset(ext = "wav", content_type = "audio/wav")]
#[case::dance_80(Class::Dance, consts::SLOW_BPM)]
#[case::dance_120(Class::Dance, consts::UNITY_BPM)]
#[case::backbeat_120(Class::Backbeat, consts::UNITY_BPM)]
#[case::halftime_120(Class::Halftime, consts::UNITY_BPM)]
#[case::halftime_150(Class::Halftime, consts::FAST_BPM)]
#[case::kickless_100(Class::Kickless, consts::KICKLESS_BPM)]
#[case::kickless_120(Class::Kickless, consts::UNITY_BPM)]
#[case::syncopated_120(Class::Syncopated, consts::UNITY_BPM)]
#[case::syncopated_125(Class::Syncopated, consts::SYNCOPATED_BPM)]
fn pop_wav(class: Class, bpm: u32) -> Vec<u8> {
    let beat = beat_frames(bpm);
    let frames = beat * consts::BARS * consts::BEATS_PER_BAR;
    let kit = Kit::new(class, beat);
    wav_from_fn(consts::SAMPLE_RATE, consts::CHANNELS, frames, |frame| {
        kit.sample(frame)
    })
}

impl Kit {
    fn new(class: Class, beat: usize) -> Self {
        let bar = beat * consts::BEATS_PER_BAR;
        Self {
            beat,
            class,
            downbeat: Wave::clicks(consts::KICK_HZ, bar, consts::KICK_BURST),
            hat: Wave::clicks(consts::HAT_HZ, beat, consts::HAT_BURST),
            kick: Wave::clicks(consts::KICK_HZ, beat, consts::KICK_BURST),
            offbeat: Wave::clicks(consts::KICK_HZ, beat, consts::SNARE_BURST),
            snare: Wave::clicks(consts::SNARE_HZ, beat * 2, consts::SNARE_BURST),
            snare_bar: Wave::clicks(consts::SNARE_HZ, bar, consts::SNARE_BURST),
            tone: Wave::Sine {
                hz: consts::TONE_HZ,
                peak: consts::TONE_PEAK,
            },
        }
    }

    fn sample(&self, frame: usize) -> i16 {
        let bar = frame / (self.beat * consts::BEATS_PER_BAR);
        match self.class {
            Class::Dance => mix(
                self.kick.sample(frame, consts::SAMPLE_RATE),
                delayed(self.snare, frame, self.beat),
            ),
            Class::Backbeat => mix(
                delayed(self.snare, frame, self.beat),
                self.hat.sample(frame, consts::SAMPLE_RATE) / 2,
            ),
            Class::Halftime => mix(
                self.downbeat.sample(frame, consts::SAMPLE_RATE),
                delayed(self.snare_bar, frame, self.beat * 2),
            ),
            Class::Kickless => {
                let tone = self.tone.sample(frame, consts::SAMPLE_RATE);
                if consts::DRUM_BARS.contains(&bar) {
                    mix3(
                        tone,
                        delayed(self.snare, frame, self.beat),
                        self.hat.sample(frame, consts::SAMPLE_RATE) / 2,
                    )
                } else {
                    tone
                }
            }
            Class::Syncopated => mix3(
                self.downbeat.sample(frame, consts::SAMPLE_RATE),
                delayed(self.offbeat, frame, self.beat / 2),
                delayed(self.snare, frame, self.beat),
            ),
        }
    }
}

fn beat_frames(bpm: u32) -> usize {
    assert!(bpm > 0, "bpm must be positive");
    assert!(
        consts::MINUTE_FRAMES.is_multiple_of(bpm),
        "integral beat duration"
    );
    usize::try_from(consts::MINUTE_FRAMES / bpm).expect("invariant: one beat fits usize")
}

fn delayed(wave: Wave, frame: usize, offset: usize) -> i16 {
    frame
        .checked_sub(offset)
        .map_or(0, |at| wave.sample(at, consts::SAMPLE_RATE))
}

fn mix(left: i16, right: i16) -> i16 {
    left.saturating_add(right)
}

fn mix3(a: i16, b: i16, c: i16) -> i16 {
    let value = i32::from(a) + i32::from(b) + i32::from(c);
    i16::try_from(value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)))
        .expect("invariant: sample is clamped to i16")
}
