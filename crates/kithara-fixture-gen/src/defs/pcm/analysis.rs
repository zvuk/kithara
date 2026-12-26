use kithara_test_macros as kithara;
use num_traits::ToPrimitive;

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::stereo()]
fn analysis_tone() -> Vec<u8> {
    let inc = std::f64::consts::TAU * 440.0 / 44_100.0;
    (0..61 * 44_100_u32)
        .flat_map(|frame| {
            let sample = (0.5 * (inc * f64::from(frame)).sin())
                .to_f32()
                .expect("bounded sine sample fits f32");
            [sample, sample].into_iter().flat_map(f32::to_le_bytes)
        })
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::tone(440.0)]
#[case::low(80.0)]
#[case::mid(1_000.0)]
#[case::high(10_000.0)]
fn waveform_tone(freq: f32) -> Vec<u8> {
    let step = std::f32::consts::TAU * freq / 44_100.0;
    (0..16_384u16)
        .flat_map(|n| (step * f32::from(n)).sin().to_le_bytes())
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::half(vec![0.5; 8192])]
#[case::square((0..16_384).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect())]
#[case::silence(vec![0.0; 407_200])]
#[case::tiny(vec![0.5, -0.5, 0.25])]
#[case::peak_clicks({ let mut pcm = vec![0.0; 88_944]; pcm[88_211] = 1.0; pcm[88_432] = 1.0; pcm })]
#[case::opposed((0..16_384).flat_map(|_| [1.0, -1.0]).collect())]
fn analysis_values(pcm: Vec<f32>) -> Vec<u8> {
    pcm.into_iter().flat_map(f32::to_le_bytes).collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::full_spectrum()]
fn waveform_mix() -> Vec<u8> {
    let l = std::f32::consts::TAU * 80.0 / 44_100.0;
    let m = std::f32::consts::TAU * 1_000.0 / 44_100.0;
    let h = std::f32::consts::TAU * 10_000.0 / 44_100.0;
    (0..45 * 44_100u32)
        .flat_map(|n| {
            let t = n.to_f32().expect("fixture frame index fits f32");
            (0.3 * ((l * t).sin() + (m * t).sin() + (h * t).sin())).to_le_bytes()
        })
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::ranges(vec![0.1, 0.9, 0.2, 0.3, 0.8, 0.4])]
#[case::components(vec![1.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 3.0])]
#[case::short(vec![0.5, 0.25, 0.75])]
#[case::sine((0..1000_u16).map(|i| (f32::from(i) * 0.01).sin()).collect())]
fn bucket_input(samples: Vec<f32>) -> Vec<u8> {
    samples.into_iter().flat_map(f32::to_le_bytes).collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::low(60.0)]
#[case::burst(400.0)]
#[case::low_mid(401.6597700493015)]
#[case::high_mid(2688.842847934298)]
#[case::high(18_000.0)]
fn waveform_peak_tone(hz: f64) -> Vec<u8> {
    let wave = crate::signal::Wave::Sine { hz, peak: 16_384 };
    (0..88_200)
        .flat_map(|frame| (f32::from(wave.sample(frame, 44_100)) / 32_768.0).to_le_bytes())
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::antiphase(0)]
#[case::impulse(1)]
#[case::treble(2)]
fn local_peak_pcm(kind: u8) -> Vec<u8> {
    (0..45_100)
        .flat_map(|frame| {
            let n = f64::from(frame);
            let value = match kind {
                0 => {
                    (std::f64::consts::TAU * 1000.0 * n / 44_100.0).sin()
                        * if frame < 22_050 { 1.5 } else { 0.125 }
                }
                1 => {
                    if frame == 0 {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => (std::f64::consts::TAU * 21_000.0 * n / 44_100.0).sin(),
            }
            .to_f32()
            .expect("finite fixture");
            [value, if kind == 0 { -value } else { value }]
        })
        .flat_map(f32::to_le_bytes)
        .collect()
}

/// `FFmpeg` 9.1, `libswresample` 7.6.100. Native `f32`, stereo, 44100 Hz, 45100 frames.
/// `aresample=176400:resampler=swr:filter_size=64:phase_shift=10:linear_interp=1:`
/// `exact_rational=1:cutoff=0.97:filter_type=kaiser:kaiser_beta=9:internal_sample_fmt=dblp`
/// Output: `pcm_f64le`. Blocks: 88200, 88200, 4000 frames. Power divides by `B*C`.
#[kithara::asset(ext = "f64le", content_type = "application/octet-stream", embed)]
#[case::default()]
fn local_peak_reference() -> Vec<u8> {
    let blocks: [[(f64, f64); 3]; 3] = [
        [
            (1.5004654041210534, 1.1250012409393872),
            (0.12557340793354954, 0.007812522252811958),
            (0.12500054536377742, 0.007788459710562465),
        ],
        [(1.0, 2.7971349312383964e-5), (0.0, 0.0), (0.0, 0.0)],
        [
            (0.9972038269042969, 0.4515264209708317),
            (0.9972038269042969, 0.4515964102034589),
            (2.4083373213418025, 0.4545727464070414),
        ],
    ];
    blocks
        .into_iter()
        .flatten()
        .flat_map(|(peak, power)| [peak, power])
        .flat_map(f64::to_le_bytes)
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::half(88_200, 0.5, false)]
#[case::inverted(44_100, 0.5, true)]
#[case::above_unity(44_100, 1.5, false)]
#[case::checkpoint(55_125, 0.6, false)]
#[case::loud(22_050, 0.9, false)]
#[case::quiet(66_150, 0.1, false)]
#[case::faint(22_050, 0.001, false)]
fn local_tone(frames: u32, amplitude: f32, inverted: bool) -> Vec<u8> {
    (0..frames)
        .flat_map(|frame| {
            let phase = std::f64::consts::TAU * 50.0 * f64::from(frame) / 44_100.0;
            let sample = (f64::from(amplitude) * phase.sin())
                .to_f32()
                .expect("bounded amplitude fits f32");
            [sample, if inverted { -sample } else { sample }]
        })
        .flat_map(f32::to_le_bytes)
        .collect()
}

#[kithara::asset(ext = "f32le", content_type = "application/octet-stream", embed)]
#[case::stereo()]
fn local_priming() -> Vec<u8> {
    std::iter::repeat_n(2.0_f32, 1_024 * 2)
        .flat_map(f32::to_le_bytes)
        .collect()
}

/// First four output phases of the `FFmpeg` impulse in the local peak profile.
#[kithara::asset(ext = "f64le", content_type = "application/octet-stream", embed)]
#[case::default()]
fn local_impulse_reference() -> Vec<u8> {
    [
        1.0,
        0.9000832353317271,
        0.6359607479461544,
        0.2994068400760173,
    ]
    .into_iter()
    .flat_map(f64::to_le_bytes)
    .collect()
}
