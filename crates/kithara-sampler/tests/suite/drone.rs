use kithara_dsp::{
    filter::Response,
    spectrum::{Fft, FftLen, HopFraction, SpectralSustain},
};
use kithara_platform::time::Duration;
use kithara_sampler::{
    Adsr, Command, Lfo, LfoWave, ModRoute, ModSource, ModTarget, Refusal, SamplerConfig,
    SamplerError, SlotId, Start, VoiceFilter, ZeroRateMode, sampler,
};
use kithara_test_utils::{
    bufpool::{pools, pools_with_budget},
    kithara,
};

use super::{
    support::{RATE, Rig, applied_at, bits, count, hz, mono_clip},
    voices::{play, refused},
};

const FFT: usize = 256;
const OUTPUT: usize = 1024;

#[kithara::test]
fn spectral_setup_uses_the_caller_budget_and_zero_capacity_needs_no_pcm() {
    let region = pools_with_budget(0);
    assert!(sampler(SamplerConfig::builder().build(), &region).is_ok());
    let configured = SamplerConfig::builder().max_drone_voices(1).build();
    assert!(matches!(
        sampler(configured, &region),
        Err(SamplerError::Pool(_))
    ));
    let configured = SamplerConfig::builder()
        .voices(count(1))
        .max_drone_voices(usize::MAX)
        .build();
    assert!(sampler(configured, &pools()).is_ok());
}

fn pad(start: Start) -> Start {
    start.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad)
}

#[kithara::test]
fn same_frame_rate_override_frees_an_unstarted_drone() {
    for separate in [false, true] {
        let mut r = rig(&[0.25; 512], 1);
        let (voice, _) = play(&mut r, 0, 0, |s| s.with_zero_rate(ZeroRateMode::DronePad));
        assert_eq!(r.render(1), [0.25]);
        let enter = Command::Rate { voice, rate: 0.0 };
        let resume = Command::Rate { voice, rate: 1.0 };
        let next = r.control.voice().expect("generation");
        let start = Command::Start(pad(Start::new(next, SlotId(0))));
        let seq = if separate {
            r.at(1, vec![enter]);
            r.at(1, vec![resume]);
            r.at(1, vec![start])
        } else {
            r.at(1, vec![enter, resume, start])
        };
        assert_eq!(r.render(1), [0.25]);
        assert_eq!(r.outcomes().pop(), Some((seq, applied_at(1))));
        assert_eq!(r.last_report.active_voices(), 2);
    }
}

fn source() -> Vec<f32> {
    (0..512_u16)
        .map(|i| {
            let phase = f32::from(i);
            if i < 256 {
                (phase * 0.13).sin() * 0.4
            } else {
                (phase * 0.47).sin() * 0.2
            }
        })
        .collect()
}

fn rig(samples: &[f32], drones: usize) -> Rig {
    let cfg = SamplerConfig::builder()
        .voices(count(4))
        .max_drone_voices(drones)
        .build();
    Rig::with_clip(cfg, mono_clip(samples, hz(RATE)))
}

#[kithara::test]
fn drone_matches_shared_spectral_kernel_and_removes_dc() {
    for samples in [source(), vec![0.4; 512]] {
        let mut r = rig(&samples, 1);
        play(&mut r, 0, 0, pad);
        let actual = r.render(OUTPUT);
        let fft = Fft::new(FftLen::new(FFT).expect("fixed length")).expect("FFT");
        let mut kernel =
            SpectralSustain::new(fft, HopFraction::Half, 1, &pools()).expect("spectral buffers");
        let window: Vec<_> = (0..FFT)
            .map(|i| samples[i.saturating_sub(FFT / 2)])
            .collect();
        let mut expected = vec![0.0; OUTPUT];
        kernel
            .process(&window, &mut expected)
            .expect("window shape");
        assert_eq!(bits(&actual), bits(&expected));
        if samples[0] == 0.4 {
            assert_eq!(actual, vec![0.0; OUTPUT]);
        } else {
            assert!(actual.iter().any(|&v| v != 0.0));
        }
    }
}

#[kithara::test]
fn scrub_changes_future_hops_and_spectral_dsp_is_partition_invariant() {
    let run = |scrub, blocks: &[usize]| {
        let mut r = rig(&source(), 1);
        let (voice, _) = play(&mut r, 0, 0, |s| {
            pad(s)
                .with_adsr(Adsr::builder().attack(Duration::from_millis(1)).build())
                .with_filter(VoiceFilter::svf(Response::LowPass, 1800.0, 0.8))
                .with_lfo(Lfo::new(LfoWave::Sine, 7.0))
                .with_routes(vec![
                    ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.2),
                    ModRoute::new(ModSource::Envelope, ModTarget::FilterCutoffOctaves, 0.4),
                ])
        });
        if scrub {
            r.at(
                129,
                vec![Command::Scrub {
                    voice,
                    position: 400.0,
                }],
            );
        }
        r.render_blocks(blocks)
    };
    let baseline = run(false, &[OUTPUT]);
    let changed = run(true, &[OUTPUT]);
    let partitioned = run(true, &[1, 63, 65, 127, 3, 257, 508]);
    assert_eq!(bits(&baseline[..129]), bits(&changed[..129]));
    assert_ne!(bits(&baseline[512..]), bits(&changed[512..]));
    assert_eq!(bits(&changed), bits(&partitioned));
}

#[kithara::test]
fn drone_capacity_covers_fade_and_rejected_batch_keeps_history() {
    let samples = vec![0.0; 512];
    let mut r = rig(&samples, 1);
    let (voice, _) = play(&mut r, 0, 0, pad);
    r.render(1);
    r.outcomes();
    r.at(1, vec![Command::Rate { voice, rate: 1.0 }]);
    play(&mut r, 64, 0, pad);
    play(&mut r, 65, 0, pad);
    r.render(65);
    let outcomes = r.outcomes();
    assert_eq!(outcomes[1].1, refused(Refusal::DroneVoices));
    assert!(matches!(
        outcomes[2].1,
        kithara_command::Outcome::Applied { .. }
    ));

    let run = |reject| {
        let mut r = rig(&source(), 1);
        let (voice, _) = play(&mut r, 0, 0, pad);
        if reject {
            let next = r.control.voice().expect("generation");
            let start = Command::Start(pad(Start::new(next, SlotId(0))));
            r.at(128, vec![Command::Stop(voice), start, Command::Stop(voice)]);
        }
        r.render(OUTPUT)
    };
    assert_eq!(bits(&run(false)), bits(&run(true)));
    let mut disabled = rig(&source(), 0);
    play(&mut disabled, 0, 0, pad);
    assert_eq!(disabled.render(8), [0.0; 8]);
    assert_eq!(disabled.outcomes()[0].1, refused(Refusal::DroneVoices));
}

#[kithara::test]
fn spectral_slots_reset_after_fade_and_voice_reuse() {
    let samples = source();
    let mut r = rig(&samples, 1);
    let (voice, _) = play(&mut r, 0, 0, pad);
    let first = r.render(OUTPUT);
    r.at(1024, vec![Command::Rate { voice, rate: 1.0 }]);
    r.at(
        1088,
        vec![
            Command::Rate { voice, rate: 0.0 },
            Command::Scrub {
                voice,
                position: 0.0,
            },
        ],
    );
    r.render(64);
    let reacquired = r.render(OUTPUT);
    assert_eq!(bits(&first[64..]), bits(&reacquired[64..]));
    r.next(vec![Command::Stop(voice)]);
    play(&mut r, 2112, 0, pad);
    assert_eq!(bits(&r.render(OUTPUT)), bits(&first));
}

#[kithara::test]
fn two_spectral_slots_mix_independently_and_release_capacity() {
    let samples = source();
    let mut single = rig(&samples, 1);
    play(&mut single, 0, 0, pad);
    let expected = single.render(OUTPUT);
    let mut double = rig(&samples, 2);
    let (voice, _) = play(&mut double, 0, 0, pad);
    play(&mut double, 0, 0, pad);
    let actual = double.render(OUTPUT);
    assert_eq!(actual, expected.iter().map(|x| x + x).collect::<Vec<_>>());
    double.next(vec![Command::Release(voice)]);
    play(&mut double, 1024, 0, pad);
    double.render(1);
    assert_eq!(double.last_report.active_voices(), 2);
}
