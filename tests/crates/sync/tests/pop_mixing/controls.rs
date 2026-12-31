use kithara_integration_tests::cochlea::phase::Verdict;
use kithara_test_fixtures::{analysis_beat_fixtures::pop_controls, assets};

#[path = "backbeat.rs"]
mod backbeat;

#[kithara::test]
fn backbeat_oracle_rejects_twenty_ms_delay() {
    let [aligned, shifted] = backbeat::reports();
    assert!(aligned.complete, "{aligned:?}");
    assert_eq!(aligned.windows[0].verdict, Verdict::Passed);
    assert_eq!(shifted.windows[0].verdict, Verdict::Failed);
    assert_eq!(shifted.windows[0].sides[1].offsets.len(), 8);
}

const HEADER: usize = 44;

fn pcm_extent(bytes: &[u8]) -> (u32, u32) {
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
    for (class, bpm, wav) in pop_controls() {
        let bytes = wav.bytes();
        let samples = decode(bytes);
        let (rate, frames) = pcm_extent(bytes);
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
    let samples = decode(assets::pop_wav_dance_120().bytes());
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
    let dance = decode(assets::pop_wav_dance_120().bytes());
    let samples = decode(assets::pop_wav_backbeat_120().bytes());
    let beat = samples.len() / BEATS;
    assert!(crossings(at(&samples, 0)) > crossings(at(&dance, 0)));
    assert!(peak(at(&samples, beat)) > peak(at(&samples, beat / 2)));
    assert!(peak(at(&samples, beat * 3)) > peak(at(&samples, beat * 2 + beat / 2)));
    assert!(crossings(at(&samples, beat)) > crossings(at(&dance, 0)));
}

#[kithara::test]
fn halftime_places_the_snare_on_beat_three() {
    let samples = decode(assets::pop_wav_halftime_120().bytes());
    let beat = samples.len() / BEATS;
    assert!(crossings(at(&samples, 0)) < crossings(at(&samples, beat * 2)));
    assert!(peak(at(&samples, beat * 2)) > peak(at(&samples, beat)));
    assert!(peak(at(&samples, beat * 2)) > peak(at(&samples, beat * 3)));
    assert!(peak(at(&samples, beat * 6)) > peak(at(&samples, beat * 5)));
}

#[kithara::test]
fn kickless_keeps_a_tone_when_drums_are_silent() {
    let samples = decode(assets::pop_wav_kickless_120().bytes());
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
    let dance = decode(assets::pop_wav_dance_120().bytes());
    let samples = decode(assets::pop_wav_syncopated_120().bytes());
    let beat = samples.len() / BEATS;
    let half = beat / 2;
    assert!(peak(at(&samples, 0)) > 0);
    assert!(peak(at(&samples, half)) > peak(at(&dance, half)) * 2);
    assert!(peak(at(&samples, beat + half)) > peak(at(&dance, beat + half)) * 2);
    assert!(crossings(at(&samples, half)) < crossings(at(&samples, beat)));
}
