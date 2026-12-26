use kithara_dsp::{
    curve::CurveShape,
    filter::{Response, Type},
};
use kithara_platform::time::Duration;
use kithara_sampler::{
    Adsr, Clip, Command, DfdSlice, Lfo, LfoWave, ModRoute, ModSource, ModTarget, Refusal,
    SamplerConfig, SlotId, Start, VoiceFilter, ZeroRateMode,
};
use kithara_test_utils::kithara;

use super::{
    support::{RAMP, RATE, Rig, applied_at, bits, config, count, hz, mono_clip},
    voices::{play, refused},
};

const SVF: VoiceFilter = VoiceFilter::svf(Response::LowPass, 800.0, 0.707);
const HP: VoiceFilter = VoiceFilter::biquad(Type::HighPass, 4000.0, 0.707);
const STAGE: Duration = Duration::from_nanos(83_333);

fn env(c: CurveShape) -> Adsr {
    let b = Adsr::builder()
        .attack(STAGE)
        .decay(STAGE)
        .sustain(0.5)
        .release(STAGE);
    b.attack_curve(c).decay_curve(c).release_curve(c).build()
}

fn route(source: ModSource, target: ModTarget, amount: f64) -> Vec<ModRoute> {
    vec![ModRoute::new(source, target, amount)]
}

fn r16<F: FnOnce(Start) -> Start>(clip: Clip, f: F) -> Vec<f32> {
    let mut rig = Rig::with_clip(config(2, 16, 128), clip);
    play(&mut rig, 0, 0, f);
    rig.render(16)
}

fn drn(voices: usize) -> Rig {
    let p = [0.2, -0.3, 0.25, -0.15, 0.8, -0.7, 0.75, -0.85];
    let c = SamplerConfig::builder()
        .voices(count(voices))
        .max_drone_voices(1)
        .build();
    Rig::with_clip(c, mono_clip(&p, hz(RATE)))
}

#[kithara::test]
fn filtered_tail_gap_is_silent_until_resident_audio_resumes() {
    for filter in [SVF, HP] {
        let mut rig = Rig::new(config(1, 16, 64));
        let head = mono_clip(&[1.0; 2], hz(RATE));
        let dfd = DfdSlice::try_new(head.clone(), 0, 6, Some((4, head))).expect("valid heads");
        rig.next(vec![Command::Bind {
            slot: SlotId(0),
            backing: Some(dfd.into()),
        }]);
        play(&mut rig, 0, 0, |s| s.with_filter(filter));
        let out = rig.render(6);
        assert_eq!(rig.last_report.tail_underruns(), 2);
        assert_eq!(out[2..4], [0.0; 2]);
        assert!(out[1] != 0.0 && out[4] != 0.0);
    }
}

#[kithara::test]
fn invalid_designs_and_overflowing_routes_leave_the_slot_usable() {
    let mut rig = Rig::new(config(1, 16, 64));
    let nyquist = f64::from(RATE) / 2.0;
    let filters = [
        VoiceFilter::svf(Response::LowPass, 4.0, 0.707),
        VoiceFilter::svf(Response::LowPass, nyquist, 0.707),
        VoiceFilter::biquad(Type::HighPass, 4000.0, 0.0),
        VoiceFilter::biquad(Type::LowPass, nyquist.next_down(), 0.707),
        VoiceFilter::biquad(Type::LowShelf(f64::NAN), 800.0, 1.0),
        VoiceFilter::biquad(Type::PeakingEQ(f64::MAX), 800.0, 1.0),
    ];
    for (at, filter) in (0..).zip(filters) {
        let (id, _) = play(&mut rig, at, 0, |s| s.with_filter(filter));
        assert_eq!(rig.render(1), [0.0]);
        assert_eq!(rig.outcomes()[0].1, refused(Refusal::Filter(id)));
    }
    let (voice, _) = play(&mut rig, 6, 0, |s| s);
    for target in [
        ModTarget::PitchOctaves,
        ModTarget::Gain,
        ModTarget::FilterCutoffOctaves,
        ModTarget::FilterResonance,
    ] {
        let routes = route(ModSource::Envelope, target, f64::MAX);
        rig.at(6, vec![Command::Modulate { voice, routes }]);
    }
    assert_eq!(rig.render(8), RAMP);
    let outcomes = rig.outcomes();
    assert_eq!(outcomes.len(), 5);
    assert_eq!(outcomes[0].1, applied_at(6));
    assert!(
        outcomes[1..]
            .iter()
            .all(|i| i.1 == refused(Refusal::ModRoute(voice)))
    );
}

#[kithara::test]
fn unstable_modulated_biquad_never_uses_stale_coefficients() {
    let mut rig = Rig::new(config(1, 16, 64));
    let (voice, _) = play(&mut rig, 0, 0, |s| s.with_filter(HP));
    for (at, shift) in [(2, 3.0), (4, 0.0)] {
        let routes = route(ModSource::Envelope, ModTarget::FilterCutoffOctaves, shift);
        rig.at(at, vec![Command::Modulate { voice, routes }]);
    }
    let out = rig.render(6);
    assert_eq!(out[2..4], [0.0; 2]);
    assert!(out[1] != 0.0 && out[4] != 0.0);
}

#[kithara::test]
fn envelope_release_stop_and_invalid_sustain() {
    let rig1 = |clip: &Clip| Rig::with_clip(config(1, 16, 64), clip.clone());
    let c = CurveShape::cubic(0.25, 0.75).expect("invariant: cubic");
    let ones = mono_clip(&[1.0; 32], hz(RATE));
    let (lin, r) = (env(CurveShape::LINEAR), Refusal::Voices);
    let mut rig = rig1(&ones);
    let (v1, _) = play(&mut rig, 0, 0, |s| s.with_adsr(lin));
    rig.at(8, vec![Command::Release(v1)]);
    play(&mut rig, 10, 0, |s| s);
    let got = rig.render(12);
    assert_eq!(&got[..8], &[0.25, 0.5, 0.75, 1.0, 0.875, 0.75, 0.625, 0.5]);
    assert_eq!(&got[8..], &[0.375, 0.25, 0.125, 0.0]);
    assert_eq!(rig.outcomes().last().expect("invariant: r").1, refused(r));
    play(&mut rig, 12, 0, |s| s);
    assert_eq!(rig.render(4), vec![1.0; 4]);
    let mut sh = rig1(&ones);
    let (vs, _) = play(&mut sh, 0, 0, |s| s.with_adsr(env(c)));
    let hd = sh.render(8);
    assert_eq!(&hd[..4], &[0.2265625, 0.5, 0.7734375, 1.0]);
    assert_eq!(&hd[4..], &[0.88671875, 0.75, 0.61328125, 0.5]);
    sh.at(8, vec![Command::Release(vs)]);
    assert_eq!(sh.render(4), [0.38671875, 0.25, 0.11328125, 0.0]);
    let mut st = Rig::new(config(1, 16, 64));
    let (va, _) = play(&mut st, 0, 0, |s| s);
    st.at(4, vec![Command::Stop(va)]);
    play(&mut st, 4, 0, |s| s);
    assert_eq!(st.render(8), [1.0, 2.0, 3.0, 4.0, 1.0, 2.0, 3.0, 4.0]);
    let mut bad = rig1(&ones);
    for (at, sus) in (0..).zip([1.5, f32::NAN]) {
        let adsr = Adsr::builder().sustain(sus).build();
        let (vb, _) = play(&mut bad, at, 0, |s| s.with_adsr(adsr));
        assert_eq!(bad.render(1), [0.0]);
        assert_eq!(bad.outcomes()[0].1, refused(Refusal::Envelope(vb)));
    }
}

#[kithara::test]
fn filter_retune_slot_reuse_and_modulation() {
    let ones = mono_clip(&[1.0; 32], hz(RATE));
    let wave = mono_clip(&[1.0, -1.0, 1.0, -1.0, 0.5, -0.5, 0.5, -0.5], hz(RATE));
    let dry = r16(wave.clone(), |s| s);
    let byp = r16(wave.clone(), |s| s.with_filter(VoiceFilter::bypass()));
    let lo = r16(wave.clone(), |s| s.with_filter(SVF));
    let hi = r16(wave.clone(), |s| s.with_filter(HP));
    assert!(bits(&dry) == bits(&byp) && bits(&lo) != bits(&dry));
    assert!(bits(&hi) != bits(&dry) && hi.iter().any(|&v| v != 0.0));
    let rig1 = || Rig::with_clip(config(1, 16, 64), wave.clone());
    let mut ft = rig1();
    let (vr, _) = play(&mut ft, 0, 0, |s| s.with_filter(SVF));
    let filter = VoiceFilter::svf(Response::LowPass, 200.0, 0.707);
    ft.at(4, vec![Command::Filter { voice: vr, filter }]);
    let tu = ft.render(8);
    assert!(bits(&tu[..4]) == bits(&lo[..4]) && bits(&tu[4..]) != bits(&lo[4..8]));
    let mut ru = rig1();
    for at in [0, 8] {
        play(&mut ru, at, 0, |s| s.with_filter(SVF));
        assert_eq!(bits(&ru.render(8)), bits(&lo[..8]));
    }
    let gr = route(ModSource::Lfo, ModTarget::Gain, 0.5);
    let cases = [
        (LfoWave::Square, 0.5, 0.5),
        (LfoWave::Triangle, 0.0, 0.5),
        (LfoWave::Sine, 0.25, 1.5),
    ];
    for (w, ph, g) in cases {
        let l = Lfo::new(w, 0.0).with_phase(ph);
        let p = r16(ones.clone(), |s| s.with_lfo(l).with_routes(gr.clone()));
        assert_eq!(p, vec![g; 16]);
    }
    let sq = Lfo::new(LfoWave::Square, 0.0);
    let pr = route(ModSource::Lfo, ModTarget::PitchOctaves, 1.0);
    let rm = mono_clip(&RAMP, hz(RATE));
    let pt = r16(rm, |s| s.with_lfo(sq).with_routes(pr));
    assert_eq!(pt[..4], [1.0, 3.0, 5.0, 7.0]);
    let er = route(ModSource::Envelope, ModTarget::Gain, 1.0);
    let ak = Adsr::builder().attack(STAGE).build();
    let gt = r16(ones.clone(), |s| s.with_adsr(ak).with_routes(er));
    assert_eq!(gt[..4], [0.3125, 0.75, 1.3125, 2.0]);
    for tgt in [ModTarget::FilterCutoffOctaves, ModTarget::FilterResonance] {
        let mr = route(ModSource::Lfo, tgt, 0.5);
        let p = r16(wave.clone(), |s| {
            s.with_filter(SVF).with_lfo(sq).with_routes(mr)
        });
        assert_ne!(bits(&p), bits(&lo));
    }
    let mut cp = Rig::with_clip(config(2, 16, 128), ones);
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.1); 5];
    let (first, _) = play(&mut cp, 0, 0, |s| s.with_routes(routes.clone()));
    let (voice, _) = play(&mut cp, 0, 0, |s| s);
    cp.at(1, vec![Command::Modulate { voice, routes }]);
    cp.render(4);
    let outcomes = cp.outcomes();
    assert_eq!(outcomes[0].1, refused(Refusal::ModCapacity(first)));
    assert_eq!(outcomes[2].1, refused(Refusal::ModCapacity(voice)));
}

#[kithara::test]
fn envelope_routes_match_pitch_cutoff_and_resonance_oracles() {
    let adsr = Adsr::builder().sustain(0.5).build();
    let pitched = r16(mono_clip(&RAMP, hz(RATE)), |s| {
        s.with_adsr(adsr)
            .with_routes(route(ModSource::Envelope, ModTarget::PitchOctaves, 2.0))
    });
    assert_eq!(&pitched[..4], &[0.5, 1.5, 2.5, 3.5]);
    let clip = mono_clip(&[1.0, -1.0, 0.5, -0.5, 0.2, -0.2, 0.1, -0.1], hz(RATE));
    for (target, amount, hz, q) in [
        (ModTarget::FilterCutoffOctaves, 2.0, 1600.0, 0.707),
        (ModTarget::FilterResonance, 1.0, 800.0, 0.707 + 0.5),
    ] {
        let expected = r16(clip.clone(), |s| {
            s.with_adsr(adsr)
                .with_filter(VoiceFilter::svf(Response::LowPass, hz, q))
        });
        let actual = r16(clip.clone(), |s| {
            s.with_adsr(adsr).with_filter(SVF).with_routes(route(
                ModSource::Envelope,
                target,
                amount,
            ))
        });
        assert_eq!(bits(&actual), bits(&expected));
    }
}

#[kithara::test]
fn exact_modulation_capacity_replacement_and_lfo_retarget_keep_phase() {
    let mut rig = Rig::with_clip(config(1, 16, 64), mono_clip(&[1.0; 32], hz(RATE)));
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.25); 4];
    let lfo = Lfo::new(LfoWave::Square, 0.0).with_phase(0.25);
    let (voice, _) = play(&mut rig, 0, 0, |s| s.with_lfo(lfo).with_routes(routes));
    rig.at(
        2,
        vec![Command::Lfo {
            voice,
            lfo: Lfo::new(LfoWave::Square, 0.0).with_phase(0.75),
        }],
    );
    let replacement = route(ModSource::Envelope, ModTarget::Gain, 0.5);
    rig.at(
        4,
        vec![Command::Modulate {
            voice,
            routes: replacement.clone(),
        }],
    );
    let excessive = vec![replacement[0]; 5];
    rig.at(
        6,
        vec![Command::Modulate {
            voice,
            routes: excessive,
        }],
    );
    assert_eq!(rig.render(8), [2.0, 2.0, 2.0, 2.0, 1.5, 1.5, 1.5, 1.5]);
    assert_eq!(rig.outcomes()[3].1, refused(Refusal::ModCapacity(voice)));
}

#[kithara::test]
fn drone_scrub_crossfade_capacity_and_partition() {
    let pad = |s: Start| s.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad);
    let ak = Adsr::builder().attack(STAGE).build();
    let lin = env(CurveShape::LINEAR);
    let mut d = drn(2);
    let gm = route(ModSource::Lfo, ModTarget::Gain, 0.25);
    let sn = Lfo::new(LfoWave::Sine, 8.0);
    let (voice, _) = play(&mut d, 0, 0, |s| {
        let s = pad(s).with_span(0..8).with_adsr(ak).with_filter(SVF);
        s.with_lfo(sn).with_routes(gm)
    });
    let hl = d.render(16);
    assert!(hl.iter().copied().all(f32::is_finite) && hl.iter().any(|s| *s != 0.0));
    assert!(hl.windows(2).any(|p| p[0] != p[1]));
    let position = 1.0;
    d.at(16, vec![Command::Scrub { voice, position }]);
    let lf = d.render(8);
    let position = 6.0;
    d.at(24, vec![Command::Scrub { voice, position }]);
    assert_ne!(bits(&lf), bits(&d.render(8)));
    play(&mut d, 32, 1, pad);
    d.render(4);
    assert_eq!(d.outcomes()[3].1, refused(Refusal::DroneVoices));
    d.at(36, vec![Command::Rate { voice, rate: 1.0 }]);
    play(&mut d, 99, 1, pad);
    play(&mut d, 100, 1, pad);
    d.render(65);
    let outcomes = d.outcomes();
    assert_eq!(outcomes[1].1, refused(Refusal::DroneVoices));
    assert_eq!(outcomes[2].1, applied_at(100));
    assert_eq!(d.last_report.active_voices(), 2);
    let mut sw = drn(1);
    let (voice, _) = play(&mut sw, 0, 0, |s| s.with_zero_rate(ZeroRateMode::DronePad));
    sw.at(4, vec![Command::Rate { voice, rate: 0.0 }]);
    assert!(sw.render(16)[4..].iter().any(|s| *s != 0.0));
    let mut rf = drn(1);
    let (rz, sq0) = play(&mut rf, 0, 0, |s| s.with_rate(0.0));
    rf.render(2);
    assert_eq!(rf.outcomes(), vec![(sq0, refused(Refusal::Rate(rz)))]);
    let (mut wh, mut pa) = (drn(2), drn(2));
    for x in [&mut wh, &mut pa] {
        let (l1, l2) = (
            Lfo::new(LfoWave::Sine, 6.0),
            Lfo::new(LfoWave::Triangle, 4.0),
        );
        let r1 = route(ModSource::Lfo, ModTarget::Gain, 0.25);
        let r2 = route(ModSource::Lfo, ModTarget::FilterCutoffOctaves, 0.5);
        let (a, _) = play(x, 0, 0, |s| {
            let s = s.with_rate(0.5).with_span(0..8).with_adsr(lin);
            s.with_filter(SVF).with_lfo(l1).with_routes(r1)
        });
        play(x, 1, 1, |s| {
            pad(s).with_filter(HP).with_lfo(l2).with_routes(r2)
        });
        x.at(40, vec![Command::Release(a)]);
    }
    let one = wh.render(64);
    let many = pa.render_blocks(&[3, 7, 1, 12, 5, 19, 17]);
    assert!(bits(&one) == bits(&many) && one.iter().any(|s| *s != 0.0));
}
