use kithara_command::{Outcome, Rejection};
use kithara_dsp::{
    curve::CurveShape,
    filter::{Response, Type},
};
use kithara_platform::time::Duration;
use kithara_sampler::{
    Adsr, Clip, Command, Lfo, LfoWave, ModRoute, ModSource, ModTarget, Refusal, SamplerConfig,
    SlotId, Start, VoiceFilter, VoiceId, Voices, ZeroRateMode,
};
use kithara_test_utils::kithara;

use super::support::{RAMP, RATE, Rig, bits, config, count, hz, mono_clip};

fn env(c: CurveShape) -> Adsr {
    let h = Duration::from_nanos(83_333);
    let b = Adsr::builder().attack(h).decay(h).sustain(0.5).release(h);
    b.attack_curve(c).decay_curve(c).release_curve(c).build()
}

fn go<F: FnOnce(Start) -> Start>(rig: &mut Rig, at: i64, slot: usize, f: F) -> VoiceId {
    let v = rig.control.voice();
    let s = f(Start::new(v, SlotId(slot)));
    rig.at(at, vec![Command::Start(s)]);
    v
}

fn r16<F: FnOnce(Start) -> Start>(clip: Clip, f: F) -> Vec<f32> {
    let mut rig = Rig::with_clip(config(2, 16, 128), clip);
    go(&mut rig, 0, 0, f);
    rig.render(16)
}

fn drn(voices: usize) -> Rig {
    let p = [0.2, -0.3, 0.25, -0.15, 0.8, -0.7, 0.75, -0.85];
    let c = SamplerConfig::builder()
        .voices(count(voices))
        .slots(count(2));
    let c = c
        .commands(count(16))
        .horizon(count(128))
        .max_drone_voices(1)
        .build();
    Rig::with_clip(c, mono_clip(&p, hz(RATE)))
}

#[kithara::test]
fn dsp_contracts() {
    let rig1 = |clip: &Clip| Rig::with_clip(config(1, 16, 64), clip.clone());
    let ref_out = |r: Refusal| Outcome::<Voices>::Rejected(Rejection::Refused(r));
    let rt = |src, tgt, amt| vec![ModRoute::new(src, tgt, amt)];
    let h = Duration::from_nanos(83_333);
    let c = CurveShape::cubic(0.25, 0.75).expect("invariant: cubic");
    let ones = mono_clip(&[1.0; 32], hz(RATE));
    let wv = [1.0, -1.0, 1.0, -1.0, 0.5, -0.5, 0.5, -0.5];
    let wave = mono_clip(&wv, hz(RATE));
    let svf = VoiceFilter::svf(Response::LowPass, 800.0, 0.707);
    let hp = VoiceFilter::biquad(Type::HighPass, 4000.0, 0.707);
    let pad = |s: Start| s.with_rate(0.0).with_zero_rate(ZeroRateMode::DronePad);
    let (lin, r) = (env(CurveShape::LINEAR), Refusal::Voices);
    let mut rig = rig1(&ones);
    let v1 = go(&mut rig, 0, 0, |s| s.with_adsr(lin));
    rig.at(8, vec![Command::Release(v1)]);
    go(&mut rig, 10, 0, |s| s);
    let got = rig.render(12);
    assert_eq!(&got[..8], &[0.25, 0.5, 0.75, 1.0, 0.875, 0.75, 0.625, 0.5]);
    assert_eq!(&got[8..], &[0.375, 0.25, 0.125, 0.0]);
    assert_eq!(rig.outcomes().last().expect("invariant: r").1, ref_out(r));
    go(&mut rig, 12, 0, |s| s);
    assert_eq!(rig.render(4), vec![1.0; 4]);
    let mut sh = rig1(&ones);
    let vs = go(&mut sh, 0, 0, |s| s.with_adsr(env(c)));
    let hd = sh.render(8);
    assert_eq!(&hd[..4], &[0.2265625, 0.5, 0.7734375, 1.0]);
    assert_eq!(&hd[4..], &[0.88671875, 0.75, 0.61328125, 0.5]);
    sh.at(8, vec![Command::Release(vs)]);
    assert_eq!(sh.render(4), [0.38671875, 0.25, 0.11328125, 0.0]);
    let mut st = Rig::new(config(1, 16, 64));
    let va = go(&mut st, 0, 0, |s| s);
    st.at(4, vec![Command::Stop(va)]);
    go(&mut st, 4, 0, |s| s);
    assert_eq!(st.render(8), [1.0, 2.0, 3.0, 4.0, 1.0, 2.0, 3.0, 4.0]);
    let mut bad = rig1(&ones);
    let vb = bad.control.voice();
    for sus in [1.5, f32::NAN] {
        let s = Start::new(vb, SlotId(0));
        let adsr = Adsr::builder().sustain(sus).build();
        bad.at(0, vec![Command::Start(s.with_adsr(adsr))]);
    }
    bad.render(2);
    let o = bad.outcomes();
    assert!(o.len() == 2 && o.iter().all(|i| i.1 == ref_out(Refusal::Envelope(vb))));
    let dry = r16(wave.clone(), |s| s);
    let byp = r16(wave.clone(), |s| s.with_filter(VoiceFilter::bypass()));
    let lo = r16(wave.clone(), |s| s.with_filter(svf));
    let hi = r16(wave.clone(), |s| s.with_filter(hp));
    let lo2 = r16(wave.clone(), |s| s.with_filter(svf));
    assert!(bits(&dry) == bits(&byp) && bits(&lo) != bits(&dry));
    assert!(bits(&hi) != bits(&dry) && bits(&lo) == bits(&lo2));
    let mut ft = rig1(&wave);
    let vr = go(&mut ft, 0, 0, |s| s.with_filter(svf));
    let filter = VoiceFilter::svf(Response::LowPass, 200.0, 0.707);
    ft.at(4, vec![Command::Filter { voice: vr, filter }]);
    let tu = ft.render(8);
    assert!(bits(&tu[..4]) == bits(&lo[..4]) && bits(&tu[4..]) != bits(&lo[4..8]));
    let (mut ru, mut fr) = (rig1(&wave), rig1(&wave));
    go(&mut ru, 0, 0, |s| s.with_filter(svf));
    ru.render(8);
    go(&mut ru, 8, 0, |s| s.with_filter(svf));
    go(&mut fr, 0, 0, |s| s.with_filter(svf));
    assert_eq!(bits(&ru.render(8)), bits(&fr.render(8)));
    let mut bf = rig1(&wave);
    let vf = bf.control.voice();
    let f1 = VoiceFilter::svf(Response::LowPass, 4.0, 0.707);
    let f2 = VoiceFilter::biquad(Type::HighPass, 4000.0, 0.0);
    for f in [f1, f2] {
        let s = Start::new(vf, SlotId(0)).with_filter(f);
        bf.at(0, vec![Command::Start(s)]);
    }
    bf.render(2);
    let o = bf.outcomes();
    assert!(o.len() == 2 && o.iter().all(|i| i.1 == ref_out(Refusal::Filter(vf))));
    let gr = rt(ModSource::Lfo, ModTarget::Gain, 0.5);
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
    let pr = rt(ModSource::Lfo, ModTarget::PitchOctaves, 1.0);
    let rm = mono_clip(&RAMP, hz(RATE));
    let pt = r16(rm, |s| s.with_lfo(sq).with_routes(pr));
    assert_eq!(pt[..4], [1.0, 3.0, 5.0, 7.0]);
    let er = rt(ModSource::Envelope, ModTarget::Gain, 1.0);
    let ak = Adsr::builder().attack(h).build();
    let gt = r16(ones.clone(), |s| s.with_adsr(ak).with_routes(er));
    assert_eq!(gt[..4], [0.3125, 0.75, 1.3125, 2.0]);
    for tgt in [ModTarget::FilterCutoffOctaves, ModTarget::FilterResonance] {
        let mr = rt(ModSource::Lfo, tgt, 0.5);
        let p = r16(wave.clone(), |s| {
            s.with_filter(svf).with_lfo(sq).with_routes(mr)
        });
        assert_ne!(bits(&p), bits(&lo));
    }
    let mut cp = Rig::with_clip(config(2, 16, 128), ones);
    let voice = cp.control.voice();
    let routes = vec![ModRoute::new(ModSource::Lfo, ModTarget::Gain, 0.1); 5];
    let s0 = Start::new(voice, SlotId(0)).with_routes(routes.clone());
    cp.at(0, vec![Command::Start(s0)]);
    cp.at(0, vec![Command::Start(Start::new(voice, SlotId(0)))]);
    cp.at(1, vec![Command::Modulate { voice, routes }]);
    cp.render(4);
    let w = ref_out(Refusal::ModCapacity(voice));
    assert_eq!(cp.outcomes().iter().filter(|i| i.1 == w).count(), 2);
    let mut d = drn(2);
    let gm = rt(ModSource::Lfo, ModTarget::Gain, 0.25);
    let sn = Lfo::new(LfoWave::Sine, 8.0);
    let vd = go(&mut d, 0, 0, |s| {
        let s = pad(s).with_adsr(ak).with_filter(svf);
        s.with_lfo(sn).with_routes(gm)
    });
    let hl = d.render(16);
    assert!(hl.iter().all(|s| s.is_finite()) && hl.iter().any(|s| *s != 0.0));
    assert!(hl.windows(2).any(|p| p[0] != p[1]));
    let (voice, position) = (vd, 1.0);
    d.at(16, vec![Command::Scrub { voice, position }]);
    let lf = d.render(8);
    let position = 6.0;
    d.at(24, vec![Command::Scrub { voice, position }]);
    assert_ne!(bits(&lf), bits(&d.render(8)));
    go(&mut d, 32, 1, pad);
    d.render(4);
    let d_r = ref_out(Refusal::DroneVoices);
    assert_eq!(d.outcomes().last().expect("invariant: r").1, d_r);
    let mut sw = drn(1);
    let voice = go(&mut sw, 0, 0, |s| s.with_zero_rate(ZeroRateMode::DronePad));
    sw.at(4, vec![Command::Rate { voice, rate: 0.0 }]);
    assert!(sw.render(16)[4..].iter().any(|s| *s != 0.0));
    let mut rf = drn(1);
    let rz = rf.control.voice();
    let s0 = Command::Start(Start::new(rz, SlotId(0)).with_rate(0.0));
    let sq0 = rf.at(0, vec![s0]);
    rf.render(2);
    assert_eq!(rf.outcomes(), vec![(sq0, ref_out(Refusal::Rate(rz)))]);
    let (mut wh, mut pa) = (drn(2), drn(2));
    for x in [&mut wh, &mut pa] {
        let (l1, l2) = (
            Lfo::new(LfoWave::Sine, 6.0),
            Lfo::new(LfoWave::Triangle, 4.0),
        );
        let r1 = rt(ModSource::Lfo, ModTarget::Gain, 0.25);
        let r2 = rt(ModSource::Lfo, ModTarget::FilterCutoffOctaves, 0.5);
        let a = go(x, 0, 0, |s| {
            let s = s.with_rate(0.5).with_span(0..8).with_adsr(lin);
            s.with_filter(svf).with_lfo(l1).with_routes(r1)
        });
        go(x, 1, 1, |s| {
            pad(s).with_filter(hp).with_lfo(l2).with_routes(r2)
        });
        x.at(40, vec![Command::Release(a)]);
    }
    let one = wh.render(64);
    let many = pa.render_blocks(&[3, 7, 1, 12, 5, 19, 17]);
    assert!(bits(&one) == bits(&many) && one.iter().any(|s| *s != 0.0));
}
