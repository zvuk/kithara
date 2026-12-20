use std::path::Path;

use kithara_effects::LimiterConfig;
use kithara_fixture_media::{signal, signal::Wave};

pub(super) fn generate(output: &Path) {
    let held = signal::metronome_held(f32::from(LimiterConfig::default().ceiling()));
    write_pcm(
        output,
        "host_metronome_tone",
        signal::metronome_tone(&held).into_iter(),
    );
    write_pcm(output, "host_metronome_held", held.into_iter());
    write_pcm(
        output,
        "eq_sine_440",
        (0..48_000_u16)
            .map(|frame| (f32::from(frame) * 440.0 * std::f32::consts::TAU / 48_000.0).sin()),
    );
    write_pcm(
        output,
        "hero_wave_levels",
        (0..4_096_u16).map(|index| 0.3 + (f32::from(index) * 0.017).sin().abs() * 0.6),
    );
    let sine: Vec<_> = (0..8_192)
        .map(|frame| f32::from(Wave::sine(440.0).sample(frame, 48_000)))
        .collect();
    write_pcm(
        output,
        "harmonic_1",
        sine.iter().map(|sample| sample / 32_768.0),
    );
    for harmonic in 2_u32..=8 {
        let wave = Wave::sine(440.0 * f64::from(harmonic));
        write_pcm(
            output,
            &format!("harmonic_{harmonic}"),
            normalized(wave, 48_000, 4_096),
        );
    }
    write_pcm(
        output,
        "sawtooth",
        normalized(Wave::Sawtooth, 48_000, 4_096),
    );
    write_pcm(
        output,
        "spectrum_mix",
        sine[..4_096].iter().enumerate().map(|(frame, sine)| {
            let saw = f32::from(Wave::Sawtooth.sample(frame, 48_000));
            sine.mul_add(0.5, saw) / 65_536.0
        }),
    );
    write_pcm(output, "spectrum_dc", (0..4_096).map(|_| 0.75_f32));
    write_pcm(
        output,
        "spectrum_nyquist",
        (0..4_096_usize).map(|n| if n.is_multiple_of(2) { 1.0 } else { -1.0 }),
    );
    let mut noise_state = 0x9e37_79b9_7f4a_7c15_u64;
    write_pcm(
        output,
        "spectrum_noise",
        (0..4_096).map(|_| {
            noise_state = noise_state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let bits = u16::try_from(noise_state >> 48).unwrap_or(0);
            let unit = f32::from(bits) / f32::from(u16::MAX);
            2.0 * unit - 1.0
        }),
    );
    let low = Wave::Sine {
        hz: 1_000.0,
        peak: i16::MAX / 2,
    };
    let high = Wave::Sine {
        hz: 30_000.0,
        peak: i16::MAX / 2,
    };
    write_pcm(
        output,
        "glide_two_tones",
        (0..4_096).map(|frame| {
            (f32::from(low.sample(frame, 96_000)) + f32::from(high.sample(frame, 96_000)))
                / 32_768.0
        }),
    );
}

fn normalized(wave: Wave, rate: u32, frames: usize) -> impl Iterator<Item = f32> {
    (0..frames).map(move |frame| f32::from(wave.sample(frame, rate)) / 32_768.0)
}

fn write_pcm(output: &Path, name: &str, samples: impl Iterator<Item = f32>) {
    let bytes: Vec<_> = samples.flat_map(f32::to_le_bytes).collect();
    std::fs::write(output.join(format!("{name}.f32le")), bytes)
        .expect("write prepared portable PCM");
}
