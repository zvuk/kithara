use std::f32::consts::TAU;

use kithara_test_fixtures::signal::{Wave, wav_from_fn};

pub(super) fn backbeats() -> Vec<[f32; 2]> {
    let mut pcm = vec![[0.0_f32; 2]; 384_000];
    for beat in (1..16).step_by(2) {
        for (i, frame) in pcm[beat * 24_000..].iter_mut().take(1920).enumerate() {
            let time = f32::from(u16::try_from(i).expect("short pulse")) / 48_000.0;
            let sample = [780.0_f32, 1510.0, 2190.0, 3010.0]
                .into_iter()
                .map(|hz| (time * hz * TAU).cos() * (-90.0 * time).exp() * 0.12)
                .sum();
            *frame = [sample; 2];
        }
    }
    pcm
}

mod consts {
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

#[must_use]
pub(super) fn wav(class: &str, bpm: u32) -> Vec<u8> {
    let beat = beat_frames(bpm);
    let frames = beat * consts::BARS * consts::BEATS_PER_BAR;
    let kit = Kit::new(Class::parse(class), beat);
    wav_from_fn(consts::SAMPLE_RATE, consts::CHANNELS, frames, |frame| {
        kit.sample(frame)
    })
}

impl Class {
    fn parse(class: &str) -> Self {
        match class {
            "dance" => Self::Dance,
            "backbeat" => Self::Backbeat,
            "halftime" => Self::Halftime,
            "kickless" => Self::Kickless,
            "syncopated" => Self::Syncopated,
            _ => panic!("unknown control class {class}"),
        }
    }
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
                scale(self.hat.sample(frame, consts::SAMPLE_RATE), 1, 2),
            ),
            Class::Halftime => mix(
                self.downbeat.sample(frame, consts::SAMPLE_RATE),
                delayed(self.snare_bar, frame, self.beat * 2),
            ),
            Class::Kickless => {
                let tone = self.tone.sample(frame, consts::SAMPLE_RATE);
                if (4..12).contains(&bar) {
                    mix3(
                        tone,
                        delayed(self.snare, frame, self.beat),
                        scale(self.hat.sample(frame, consts::SAMPLE_RATE), 1, 2),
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
    let numer = 60_u64 * u64::from(consts::SAMPLE_RATE);
    assert!(
        numer.is_multiple_of(u64::from(bpm)),
        "bpm must divide one beat in frames"
    );
    usize::try_from(numer / u64::from(bpm)).expect("beat frames fit usize")
}

fn delayed(wave: Wave, frame: usize, offset: usize) -> i16 {
    frame
        .checked_sub(offset)
        .map_or(0, |at| wave.sample(at, consts::SAMPLE_RATE))
}

fn mix(left: i16, right: i16) -> i16 {
    sat(i32::from(left) + i32::from(right))
}

fn mix3(a: i16, b: i16, c: i16) -> i16 {
    sat(i32::from(a) + i32::from(b) + i32::from(c))
}

fn sat(value: i32) -> i16 {
    i16::try_from(value.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).expect("sat fits i16")
}

fn scale(sample: i16, numer: i16, denom: i16) -> i16 {
    sat(i32::from(sample) * i32::from(numer) / i32::from(denom))
}

const HEADER: usize = 44;

pub(super) fn pcm_extent(bytes: &[u8]) -> (u32, u32) {
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(
        u16::from_le_bytes(bytes[20..22].try_into().expect("fmt")),
        1
    );
    assert_eq!(u16::from_le_bytes(bytes[22..24].try_into().expect("ch")), 1);
    let rate = u32::from_le_bytes(bytes[24..28].try_into().expect("rate"));
    assert!(rate > 0);
    assert_eq!(
        u16::from_le_bytes(bytes[34..36].try_into().expect("bits")),
        16
    );
    let declared = u32::from_le_bytes(bytes[40..44].try_into().expect("data length"));
    assert_eq!(
        usize::try_from(declared).expect("data size"),
        bytes.len() - HEADER
    );
    assert!(declared.is_multiple_of(2));
    (rate, declared / 2)
}

#[cfg(test)]
mod tests {
    use super::{HEADER, pcm_extent, wav};

    const WINDOW: usize = 512;
    const BEATS: usize = 64;

    fn decode(bytes: &[u8]) -> Vec<i16> {
        bytes[HEADER..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect()
    }

    fn peak(samples: &[i16]) -> i32 {
        samples
            .iter()
            .map(|sample| i32::from(sample.unsigned_abs()))
            .max()
            .unwrap_or(0)
    }

    fn crossings(samples: &[i16]) -> usize {
        samples
            .windows(2)
            .filter(|pair| (pair[0] >= 0) != (pair[1] >= 0))
            .count()
    }

    fn at(samples: &[i16], frame: usize) -> &[i16] {
        &samples[frame..frame + WINDOW]
    }

    fn rms(samples: &[i16]) -> f64 {
        let sum: f64 = samples
            .iter()
            .map(|sample| {
                let value = f64::from(*sample);
                value * value
            })
            .sum();
        (sum / f64::from(u32::try_from(samples.len()).expect("len"))).sqrt()
    }

    #[kithara::test]
    fn every_class_is_sixteen_bars_of_mono_pcm16_with_beat_zero_at_origin() {
        for (class, bpm) in [
            ("dance", 80),
            ("backbeat", 120),
            ("halftime", 150),
            ("kickless", 100),
            ("syncopated", 125),
        ] {
            let bytes = wav(class, bpm);
            let samples = decode(&bytes);
            let (rate, frames) = pcm_extent(&bytes);
            assert_eq!(usize::try_from(frames).expect("PCM frames"), samples.len());
            assert_eq!(
                u64::from(frames) * u64::from(bpm),
                u64::from(rate) * 60 * u64::try_from(BEATS).expect("beats")
            );
            assert!(peak(at(&samples, 0)) > 0, "{class} beat 0");
        }
    }

    #[kithara::test]
    fn dance_places_kick_on_every_beat_and_snare_on_the_backbeat() {
        let samples = decode(&wav("dance", 120));
        let beat = samples.len() / BEATS;
        let gap = beat / 2;
        for index in 0..8 {
            let on = peak(at(&samples, index * beat));
            let off = peak(at(&samples, index * beat + gap));
            assert!(on > off * 2, "dance beat {index}: {on} vs {off}");
        }
        assert!(crossings(at(&samples, 0)) < crossings(at(&samples, beat)));
        assert!(peak(at(&samples, beat)) > peak(at(&samples, gap)));
    }

    #[kithara::test]
    fn backbeat_is_kickless_with_snare_on_two_and_four() {
        let dance = decode(&wav("dance", 120));
        let samples = decode(&wav("backbeat", 120));
        let beat = samples.len() / BEATS;
        assert!(crossings(at(&samples, 0)) > crossings(at(&dance, 0)));
        assert!(peak(at(&samples, beat)) > peak(at(&samples, beat / 2)));
        assert!(peak(at(&samples, beat * 3)) > peak(at(&samples, beat * 2 + beat / 2)));
        assert!(crossings(at(&samples, beat)) > crossings(at(&dance, 0)));
    }

    #[kithara::test]
    fn halftime_places_the_snare_on_beat_three() {
        let samples = decode(&wav("halftime", 120));
        let beat = samples.len() / BEATS;
        assert!(crossings(at(&samples, 0)) < crossings(at(&samples, beat * 2)));
        assert!(peak(at(&samples, beat * 2)) > peak(at(&samples, beat)));
        assert!(peak(at(&samples, beat * 2)) > peak(at(&samples, beat * 3)));
        assert!(peak(at(&samples, beat * 6)) > peak(at(&samples, beat * 5)));
    }

    #[kithara::test]
    fn kickless_keeps_a_tone_when_drums_are_silent() {
        let samples = decode(&wav("kickless", 120));
        let beat = samples.len() / BEATS;
        let bar = beat * 4;
        let head = &samples[..bar * 4];
        let body = &samples[bar * 4..bar * 12];
        let tail = &samples[bar * 12..];
        assert!(rms(head) > 500.0);
        assert!(rms(tail) > 500.0);
        assert!(peak(body) > peak(head) * 2);
        assert!(peak(body) > peak(tail) * 2);
        assert!(peak(at(&samples, bar * 4 + beat)) > peak(at(head, beat)));
        assert_eq!(peak(at(head, 0)), peak(at(tail, 0)));
    }

    #[kithara::test]
    fn syncopated_hits_land_halfway_between_beats() {
        let dance = decode(&wav("dance", 120));
        let samples = decode(&wav("syncopated", 120));
        let beat = samples.len() / BEATS;
        let half = beat / 2;
        assert!(peak(at(&samples, 0)) > 0);
        assert!(peak(at(&samples, half)) > peak(at(&dance, half)) * 2);
        assert!(peak(at(&samples, beat + half)) > peak(at(&dance, beat + half)) * 2);
        assert!(crossings(at(&samples, half)) < crossings(at(&samples, beat)));
    }
}
