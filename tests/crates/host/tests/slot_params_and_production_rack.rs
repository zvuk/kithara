use kithara::{
    config::Configure,
    dsp::param::{SmoothedParam64, SmootherConfig},
    effects::{
        FxPrepareError, FxSlotParam,
        MasterFx::{Drive, Glue, Sub, Tone},
        chorus::{BaseDelay, ChorusConfig, Depth},
        glue_compressor::{Amount, GlueCompressor},
    },
    host::{
        FxParamMapping, FxParamUnit, HostOwned, HostSettingsChange, HostSettingsControl,
        MetronomeConfig, production_fx_rack,
    },
    play::{
        CurveShape, DeckParameter, DeckProgram, FxSlotAddress::Rack, FxSlotRefusal, FxTarget,
        ParameterKnot, ProgramVerdict, Tempo,
    },
    warp::WarpConfig,
};
use kithara_integration_tests::offline::{OfflineHostHarness, fx_slot_with_params};
use kithara_test_utils::bufpool::pools_with_budget;
use num_traits::ToPrimitive as _;

use super::{
    Arc, BLOCK, DEFAULT_MAX_SAMPLE_RATE, DeckEffect, FxParamChange, FxParamDescriptor,
    FxRackSnapshot, FxSlot, FxSlotChange, FxSlotParamSnapshot, GlueCompressorConfig, HostConfig,
    HostSettings, LEVEL, LimiterConfig, Loud, Master, MasterFx, NonZeroU32, NonZeroUsize,
    OfflinePlayer, OfflinePlayerOptions, PlayError, PlayWorker, PlayWorkerConfig, Queue,
    QueueConfig, QueueControl, ResourcePrep, RouteKnob, SAMPLE_RATE, SessionDuckingMode,
    SessionFrame, Switch, TestPools, Transition, When, append_source_loaded, asset_source, assets,
    control, fx_slot, left, mastered_deck, play_source, pools, production_master_fx, render_blocks,
    right, route_to, second_deck, select, session, set_fx, switch,
};
use crate::fx_programs::EqInbox;

const PARAM_0: DeckParameter = DeckParameter::Fx {
    unit: 0,
    target: FxTarget::Param(0),
};

pub(crate) struct SlotScale([FxParamDescriptor; 2], f64);

impl SlotScale {
    pub(crate) fn slot(gain: f64) -> FxSlot {
        let m = Some(FxParamMapping::Linear);
        let lin = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, m).expect("l");
        let step = FxParamDescriptor::checked(0.0..=3.0, FxParamUnit::Frames, None).expect("s");
        let p0 = FxSlotParam::checked(lin.clone(), gain).expect("g");
        let p1 = FxSlotParam::checked(step.clone(), 1.0).expect("m");
        let ps = [lin, step];
        fx_slot_with_params(vec![p0, p1], move || Box::new(Self(ps.clone(), gain)))
    }
}

impl DeckEffect for SlotScale {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.0
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        for (src, dst) in input.into_iter().zip(wet) {
            for (sample, out) in src.iter().zip(dst) {
                *out = (f64::from(*sample) * self.1).to_f32().expect("f32");
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, c: FxParamChange) {
        if c.index == 0 {
            self.1 = c.value;
        }
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

fn frame_after(h: &OfflinePlayer, d: u64) -> SessionFrame {
    SessionFrame::new(i64::try_from(h.host().position() + d).expect("frame"))
}

fn assert_level(samples: &[f32], factor: f32) {
    assert!(samples.iter().all(|s| (*s - factor * LEVEL).abs() <= 1e-4));
}

async fn set_slot(h: &OfflinePlayer, at: When<SessionFrame>, v: f64) {
    let b = vec![FxSlotChange::new(Rack(0), 0, v)];
    h.host().fx(at, b).await.expect("fx");
}

async fn scale_player(gain: f64, block: u32) -> OfflinePlayer {
    let b = NonZeroU32::new(block).expect("b");
    let q = NonZeroUsize::try_from(b).expect("q");
    let warp = WarpConfig::builder().render_quantum_frames(q).build();
    let ob = OfflinePlayerOptions::builder().block_on_underrun(true);
    let opts = ob.output_block_frames(b).warp(warp).build();
    let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
    let p = OfflinePlayer::with_fx_rack(vec![SlotScale::slot(gain)], opts, SAMPLE_RATE).await;
    play_source(p, src.into()).await
}

async fn pair_player(b: u32) -> (OfflinePlayer, HostOwned<Queue<TestPools>>) {
    let h = scale_player(0.5, b).await;
    let (owned, c) = second_deck(&h).await;
    set_fx(&h, route_to(0, RouteKnob::MIN)).await;
    let open = route_to(0, RouteKnob::MAX);
    h.run(&c, move |q| q.fx(When::Next, open)).await.expect("o");
    let _ = h.render(1024).await;
    (h, owned)
}

#[kithara::test(tokio, platform = all)]
async fn slot_parameter_updates_send_and_inserts_on_one_frame_in_any_partition() {
    let mut results = [Vec::new(), Vec::new()];
    for (dst, step) in results.iter_mut().zip([64, 13]) {
        let (h, other) = pair_player(64).await;
        set_slot(&h, When::At(frame_after(&h, 173)), 1.5).await;
        for n in (0..512).step_by(step).map(|i| step.min(512 - i)) {
            dst.extend(h.render(n).await);
        }
        let snap = h.host().fx_snapshot().await;
        let p = snap.parameter(Rack(0), 0).expect("p");
        assert!(p.value() == 1.5 && p.authority().is_some());
        drop(other);
        h.close().await;
    }
    let [reg, prm] = &results;
    assert!(reg.iter().zip(prm).all(|(a, b)| a.to_bits() == b.to_bits()));
    let mono = left(reg);
    assert_level(&mono[..173], 2.0);
    assert_level(&mono[173..300], 4.0);
}

#[kithara::test(tokio, platform = all)]
async fn rejected_slot_parameter_changes_apply_nowhere() {
    let r = vec![SlotScale::slot(0.5)];
    let cfg = HostConfig::offline(pools()).fx_rack(r).build();
    let u = OfflineHostHarness::new(cfg).await.expect("u");
    let ok = FxSlotChange::new(Rack(0), 0, 1.5);
    let res = u.fx(When::At(SessionFrame::new(10)), vec![ok]).await;
    assert!(matches!(res, Err(PlayError::Untimed)));
    assert_eq!(u.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
    u.close().await;
    let (h, other_owned) = pair_player(512).await;
    let host = h.host();
    for (s, i, v) in [(1, 0, 1.0), (0, 2, 1.0), (0, 0, 2.5), (0, 1, 1.5)] {
        let res = host
            .fx(When::Next, vec![ok, FxSlotChange::new(Rack(s), i, v)])
            .await;
        assert!(matches!(res, Err(PlayError::FxSlot(_))));
    }
    let late = host.fx(When::At(SessionFrame::new(0)), vec![ok]).await;
    assert!(matches!(late, Err(PlayError::Late)));
    let inside_lead = host.fx(When::At(frame_after(&h, 511)), vec![ok]).await;
    assert!(matches!(inside_lead, Err(PlayError::Late)));
    assert_eq!(host.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
    set_slot(&h, When::At(frame_after(&h, 512)), 1.5).await;
    host.invalidate_audio_route("cancel").await.expect("r");
    assert_level(&left(&h.render(1024).await)[512..], 2.0);
    assert_eq!(host.fx_snapshot().await.value(Rack(0), 0), Some(0.5));
    drop(other_owned);
    h.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn slot_values_seed_closed_and_later_decks_while_programs_override_until_takeover() {
    let h = scale_player(0.25, 64).await;
    set_slot(&h, When::Next, 0.5).await;
    let _ = h.render(128).await;
    let p0 = h.deck_snapshot().parameter(PARAM_0).expect("p");
    assert_eq!(p0.value(), Some(0.5));
    set_fx(&h, route_to(0, RouteKnob::MAX)).await;
    let opened = left(&h.render(512).await);
    assert!(opened.iter().all(|s| *s >= 0.5 * LEVEL - 1e-4));
    assert_level(&opened[511..], 0.5);
    set_fx(&h, route_to(0, RouteKnob::MIN)).await;
    let prep = h.resource_prep().clone();
    let queue = Queue::new(QueueConfig::builder().prep(prep).build());
    let (obs, _, mut receipts) = EqInbox::new(queue);
    let (auto_owned, auto_snap) = h.host().insert_observed(obs).await.expect("auto");
    let auto_c = auto_owned.control();
    let observed = async || {
        h.run(auto_c, QueueControl::tick).await.expect("tick");
        let snapshot = auto_snap.lock();
        let (at, param) = (snapshot.at, snapshot.parameter(PARAM_0));
        drop(snapshot);
        assert_eq!(at, frame_after(&h, 0));
        param.expect("slot parameter")
    };
    let src = asset_source(&assets::fixed_constant_wav_cd_fifth_1323000());
    let id = append_source_loaded(&h, auto_c, src).await;
    h.run(auto_c, move |q| {
        q.select(id, Transition::None).expect("s");
        q.fx(When::Next, route_to(0, RouteKnob::MAX)).expect("o");
        q.play();
    })
    .await;
    let (manual_owned, manual_c) = second_deck(&h).await;
    let open = route_to(0, RouteKnob::MAX);
    let mr = h.run(&manual_c, move |q| q.fx(When::Next, open)).await;
    mr.expect("o");
    let _ = h.render(512).await;
    assert_eq!(observed().await.value(), Some(0.5));
    let s = frame_after(&h, 64);
    let e = SessionFrame::new(i64::from(s) + 4_096);
    let k0 = ParameterKnot::new(s, 1.5, CurveShape::LINEAR).expect("s");
    let k1 = ParameterKnot::new(e, 1.5, CurveShape::HOLD).expect("e");
    let progs = vec![DeckProgram::new(PARAM_0, vec![k0, k1]).expect("program")];
    let pr = h.run(auto_c, move |q| q.deck_programs(progs)).await;
    pr.expect("p");
    assert_level(&left(&h.render(256).await)[128..], 3.5);
    assert_eq!(h.host().fx_snapshot().await.value(Rack(0), 0), Some(0.5));
    assert!(observed().await.program().is_some() && receipts.try_recv().is_err());
    set_slot(&h, When::At(frame_after(&h, 101)), 0.25).await;
    let after = left(&h.render(256).await);
    assert_level(&after[100..101], 3.5);
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let mut glide = SmoothedParam64::new(0.0, 1.0, SmootherConfig::default(), rate);
    glide.set_value(1.0);
    let mut applied = [1.5];
    for sample in &after[101..] {
        glide.next_smoothed();
        glide.settle();
        applied[0] = glide.current_value();
        CurveShape::LINEAR.process(&mut applied, [1.5, 0.25]);
        assert_level(
            std::slice::from_ref(sample),
            1.5 + applied[0].to_f32().expect("gain"),
        );
    }
    assert_eq!(
        receipts.try_recv().ok(),
        Some((PARAM_0, ProgramVerdict::Superseded))
    );
    let rs = h.host().fx_snapshot().await;
    let root_auth = rs.parameter(Rack(0), 0).expect("s").authority();
    let dp = observed().await;
    assert!(root_auth.is_some() && dp.program().is_none());
    assert_eq!((dp.value(), dp.authority()), (Some(applied[0]), root_auth));
    assert_level(&left(&h.render(4096).await)[4032..], 1.75);
    let end = observed().await;
    assert_eq!((end.value(), end.authority()), (Some(0.25), root_auth));
    drop((manual_owned, auto_owned));
    h.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn one_batch_addresses_rack_and_master_slots_apart() {
    let rack = vec![SlotScale::slot(0.5), SlotScale::slot(0.5)];
    let h = mastered_deck(rack, vec![SlotScale::slot(1.0)], SessionDuckingMode::Off).await;
    set_fx(&h, route_to(0, RouteKnob::MAX)).await;
    let _ = h.render(1024).await;
    let both = vec![
        FxSlotChange::new(Rack(0), 0, 1.5),
        FxSlotChange::new(Master(0), 0, 0.25),
    ];
    let at = When::At(frame_after(&h, 600));
    h.host()
        .fx(at, both)
        .await
        .expect("one batch for both targets");
    let edited = left(&h.render(1024).await);
    assert_level(&edited[..600], 0.5);
    assert_level(&edited[600..], 0.375);
    let deck = h
        .deck_snapshot()
        .parameter(PARAM_0)
        .expect("deck parameter");
    assert_eq!(
        deck.value(),
        Some(1.5),
        "the deck reads the rack value alone"
    );
    let missing = vec![
        FxSlotChange::new(Rack(0), 0, 1.0),
        FxSlotChange::new(Master(1), 0, 1.0),
    ];
    assert!(matches!(
        h.host().fx(When::Next, missing).await,
        Err(PlayError::FxSlot(FxSlotRefusal::MissingSlot {
            slot: Master(1)
        }))
    ));
    assert_level(&left(&h.render(1024).await), 0.375);
    let snapshot = h.host().fx_snapshot().await;
    for (slot, value) in [(Rack(0), 1.5), (Master(0), 0.25)] {
        let parameter = snapshot.parameter(slot, 0).expect("published");
        assert!(parameter.value() == value && parameter.authority().is_some());
    }
    h.close().await;
}

fn shown(snapshot: &FxRackSnapshot, slot: usize) -> (Option<MasterFx>, Vec<f64>) {
    let slot = snapshot.slot(Master(slot)).expect("a master slot");
    let values = slot.params().map(FxSlotParamSnapshot::value);
    (slot.choice(), values.collect())
}

#[kithara::test(tokio, platform = all)]
async fn master_positions_recall_one_value_per_processor() {
    const ATTACK_FRAME: usize = 2048;

    let h = mastered_deck(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
    let edit = async |edits: Vec<FxSlotChange>| {
        h.host().fx(When::Next, edits).await.expect("an edit");
        let _ = h.render(8_192).await;
        let heard = left(&h.render(512).await);
        (h.host().fx_snapshot().await, heard)
    };
    let [first, second, third] = [0, 1, 2].map(Master);
    let start = h.host().fx_snapshot().await;
    let initial = [Sub, Tone, Glue, Drive].map(Some);
    for (slot, published) in start.master().iter().enumerate() {
        let assignable = slot < initial.len();
        assert_eq!(published.choice(), initial.get(slot).copied().flatten());
        assert!(
            published
                .choices()
                .eq([Sub, Tone, Glue, Drive].into_iter().filter(|_| assignable))
        );
        let enabled = published.params().last().expect("Enabled comes last");
        let domain = enabled.descriptor();
        assert_eq!((domain.range(), domain.mapping()), (&(0.0..=1.0), None));
        assert_eq!(enabled.value(), 0.0, "every position starts off");
    }
    let shown_counts = (0..5).map(|slot| shown(&start, slot).1.len());
    assert!(shown_counts.eq([2, 4, 2, 2, 12]));

    let (tone, heard) = edit(vec![
        switch(second, true),
        control(second, Tone, 0, 1.5),
        control(second, Glue, 0, 0.9),
        select(third, Some(Tone)),
        control(third, Tone, 0, 0.8),
        control(third, Glue, 0, 0.2),
        switch(third, true),
    ])
    .await;
    assert_eq!(shown(&tone, 1), (Some(Tone), vec![1.5, 1.0, 1.0, 1.0]));
    assert_eq!(shown(&tone, 2), (Some(Tone), vec![0.8, 1.0, 1.0, 1.0]));
    assert_level(&heard, 1.5 * 0.8);

    for refused in [
        select(Master(4), Some(Glue)),
        switch(Master(4), true),
        select(Master(5), None),
        control(second, Glue, 1, 0.5),
        control(second, Glue, 0, 1.5),
        control(second, Tone, 0, 0.0),
        FxSlotChange::new(second, 0, 1.0),
    ] {
        let batch = vec![select(second, None), refused];
        let refusal = h.host().fx(When::Next, batch).await;
        assert!(matches!(refusal, Err(PlayError::FxSlot(_))));
    }
    let _ = h.render(512).await;
    assert_eq!(h.host().fx_snapshot().await, tone, "nothing changed");

    let (glue, _) = edit(vec![
        select(first, Some(Tone)),
        control(first, Tone, 0, 1.9),
        switch(first, true),
        select(second, Some(Glue)),
        select(third, Some(Glue)),
    ])
    .await;
    assert_eq!(shown(&glue, 1), (Some(Glue), vec![0.9, 1.0]));
    assert_eq!(shown(&glue, 2), (Some(Glue), vec![0.2, 1.0]));
    let (drive, _) = edit(vec![select(second, Some(Drive))]).await;
    assert_eq!(shown(&drive, 1).0, Some(Drive));
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("rate");
    let latency = LimiterConfig::default().latency_frames(rate);
    h.host()
        .fx(When::Next, vec![select(second, Some(Glue))])
        .await
        .expect("recall Glue");
    let _ = h.render(ATTACK_FRAME + latency).await;
    let heard = left(&h.render(512).await);
    let back = h.host().fx_snapshot().await;
    assert_eq!(shown(&back, 1), shown(&glue, 1), "its own Amount returns");
    let distance_to_a_lone_glue = |amount| {
        let amount = Amount::checked(amount).expect("an Amount");
        let config = GlueCompressorConfig::builder().amount(amount).build();
        let mut alone = GlueCompressor::new(rate, rate, config).expect("a processor");
        let level = vec![LEVEL * 1.9; ATTACK_FRAME + heard.len()];
        let [mut pressed, mut right] = [level.clone(), level.clone()];
        let wet = [&mut pressed[..], &mut right[..]];
        alone.process([&level, &level], wet).expect("equal lengths");
        let pairs = heard.iter().zip(&pressed[ATTACK_FRAME..]);
        pairs.fold(0.0_f32, |far, (out, alone)| far.max((out - alone).abs()))
    };
    assert!(distance_to_a_lone_glue(0.9) <= 1e-4);
    let default = distance_to_a_lone_glue(f64::from(Amount::DEFAULT));
    assert!(default > 1e-2, "the default Amount sounds {default} apart");

    let off = vec![switch(third, false), switch(first, false)];
    let (empty, heard) = edit([vec![select(second, None)], off].concat()).await;
    assert_eq!(shown(&empty, 1), (None, Vec::new()), "EMPTY shows no knobs");
    assert_level(&heard, 1.0);
    h.host()
        .invalidate_audio_route("restart")
        .await
        .expect("restarted");
    let (refilled, heard) = edit(vec![select(second, Some(Tone))]).await;
    assert_eq!(shown(&refilled, 1), (Some(Tone), vec![1.5, 1.0, 1.0, 0.0]));
    assert_level(&heard, 1.0);
    let (_, heard) = edit(vec![switch(second, true)]).await;
    assert_level(&heard, 1.5);
    assert_eq!(shown(&refilled, 2), (Some(Glue), vec![0.2, 0.0]));

    let cleared = vec![select(second, None)];
    let _ = edit(cleared.clone()).await;
    let _ = edit(vec![switch(second, true)]).await;
    let (filled, heard) = edit(vec![select(second, Some(Tone))]).await;
    assert_eq!(shown(&filled, 1), shown(&refilled, 1), "EMPTY stays off");
    assert_level(&heard, 1.0);

    let _ = edit(cleared).await;
    let (at_once, heard) = edit(vec![switch(second, true), select(second, Some(Tone))]).await;
    assert_eq!(
        shown(&at_once, 1).1.last(),
        Some(&1.0),
        "one batch fills and enables"
    );
    assert_level(&heard, 1.5);

    let low = |slot, gain| {
        let slot = Master(slot);
        [
            select(slot, Some(Tone)),
            control(slot, Tone, 0, gain),
            switch(slot, true),
        ]
    };
    let peaks = [(0, 1.9), (1, 1.9), (2, 1.9), (3, 0.6)];
    let (_, heard) = edit(peaks.map(|(slot, gain)| low(slot, gain)).concat()).await;
    let full = LEVEL * 1.9 * 1.9 * 1.9 * 0.6;
    assert!(heard.iter().all(|s| (s / full - 1.0).abs() < 0.01));
    let (_, heard) = edit(low(3, 1.0).into()).await;
    assert!(heard.iter().all(|s| (0.9..=0.98).contains(s)), "limited");
    assert_eq!(h.metrics().underruns(), 0);
    h.close().await;
}

#[derive(Clone, Copy, Debug)]
enum TempoCase {
    Release,
    EnableAfter,
    ReselectAfter,
    Coincident,
}

const RETURN: usize = 4 * BLOCK;

impl TempoCase {
    fn returning(self) -> bool {
        matches!(self, Self::EnableAfter | Self::ReselectAfter)
    }
}

async fn tempo_take(wet: bool, case: TempoCase, split: usize) -> [Vec<f32>; 2] {
    let session = session(Vec::new(), production_master_fx(), SessionDuckingMode::Off).await;
    let source = asset_source(&assets::fixed_constant_wav_cd_half_441000());
    let h = play_source(session, source.into()).await;
    let host = h.host();
    let slot = Master(2);
    let returning = case.returning();
    let reselect = matches!(case, TempoCase::ReselectAfter);
    if returning {
        host.fx(When::Next, vec![switch(slot, true)])
            .await
            .expect("first enable");
        let _ = render_blocks(&h, 8).await;
        let away = if reselect {
            select(slot, Some(Tone))
        } else {
            switch(slot, false)
        };
        host.fx(When::Next, vec![away]).await.expect("retire Glue");
        let _ = render_blocks(&h, 4).await;
        let tempo = Tempo::new(150.0).expect("tempo");
        host.with(move |host| host.set_tempo(tempo))
            .await
            .expect("tempo before return");
        let _ = render_blocks(&h, 8).await;
        assert_eq!(host.with(|host| host.tempo()).await, tempo);
    }
    let start = host.position();
    let at = |offset: usize| {
        let frame = start + u64::try_from(offset).expect("frame offset");
        When::At(SessionFrame::new(i64::try_from(frame).expect("frame")))
    };
    if wet {
        let on = if reselect {
            select(slot, Some(Glue))
        } else {
            switch(slot, true)
        };
        if returning {
            let other = Master(3);
            host.fx(
                When::Next,
                vec![
                    select(other, Some(Glue)),
                    control(other, Glue, 0, 0.85),
                    switch(other, true),
                ],
            )
            .await
            .expect("first Glue");
        }
        let when = if returning { at(RETURN) } else { When::Next };
        host.fx(when, vec![control(slot, Glue, 0, 1.0), on])
            .await
            .expect("Glue");
    }
    let mut shelves = vec![control(Master(1), Tone, 0, 0.51), switch(Master(1), true)];
    if !matches!(case, TempoCase::Coincident) {
        shelves.extend([
            select(Master(0), Some(Tone)),
            control(Master(0), Tone, 0, 0.51),
            switch(Master(0), true),
        ]);
    }
    host.fx(at(20 * BLOCK), shelves).await.expect("low shelf");
    if !returning {
        let when = at(split);
        let tempo = Tempo::new(100.0).expect("tempo");
        host.with(move |host| host.configure(HostSettingsChange::Tempo(tempo), when))
            .await
            .expect("tempo during release");
        if wet && matches!(case, TempoCase::Coincident) {
            host.fx(at(split), vec![control(slot, Glue, 0, 0.75)])
                .await
                .expect("coincident Amount");
        }
    }
    let rendered = render_blocks(&h, 40).await;
    assert_eq!(h.metrics().underruns(), 0);
    h.close().await;
    [left(&rendered), right(&rendered)]
}

fn reference_glue(
    [l, r]: [&[f32]; 2],
    case: TempoCase,
    split: usize,
    timed: bool,
    (start, amount): (usize, f64),
) -> [Vec<f32>; 2] {
    let rate = NonZeroU32::new(SAMPLE_RATE).expect("sample rate");
    let definition: FxSlot = Arc::new(Switch::new(GlueCompressorConfig::default()));
    let mut glue = definition
        .prepare(rate, DEFAULT_MAX_SAMPLE_RATE, &pools())
        .expect("Glue");
    if timed && case.returning() {
        glue.set_half_beat(0.20);
    }
    let mut out = [l.to_vec(), r.to_vec()];
    let [a, b] = &mut out;
    glue.set(FxParamChange {
        index: 0,
        value: amount,
    });
    glue.set(FxParamChange {
        index: 1,
        value: 1.0,
    });
    glue.process(
        [&l[start..split], &r[start..split]],
        [&mut a[start..split], &mut b[start..split]],
    );
    if timed && !case.returning() {
        glue.set_half_beat(0.30);
    }
    if matches!(case, TempoCase::Coincident) {
        glue.set(FxParamChange {
            index: 0,
            value: 0.75,
        });
    }
    glue.process(
        [&l[split..], &r[split..]],
        [&mut a[split..], &mut b[split..]],
    );
    out
}

#[kithara::test(tokio, platform = all)]
#[case::release(TempoCase::Release)]
#[case::enable_after(TempoCase::EnableAfter)]
#[case::reselect_after(TempoCase::ReselectAfter)]
#[case::coincident(TempoCase::Coincident)]
async fn master_glue_tempo_tracks_the_applied_frame(#[case] case: TempoCase) {
    let split = 24 * BLOCK + 173;
    let [l, r] = tempo_take(false, case, split).await;
    let heard = tempo_take(true, case, split).await;
    let range = if matches!(case, TempoCase::Coincident) {
        0.24..0.27
    } else {
        0.01..0.17
    };
    for probe in [&l[split..], &r[split..]] {
        assert!(probe.iter().all(|x| range.contains(&x.abs())));
    }
    let reference = |timed: bool| {
        let start = if case.returning() { RETURN } else { 0 };
        let first = reference_glue([&l, &r], case, split, timed, (start, 1.0));
        if case.returning() {
            reference_glue(
                first.each_ref().map(Vec::as_slice),
                case,
                split,
                timed,
                (0, 0.85),
            )
        } else {
            first
        }
    };
    let expected = reference(true);
    let held = reference(false);
    if matches!(case, TempoCase::Coincident) {
        let unchanged = reference_glue([&l, &r], TempoCase::Release, split, true, (0, 1.0));
        for (edited, original) in expected.iter().zip(&unchanged) {
            assert!(
                edited[split..]
                    .iter()
                    .zip(&original[split..])
                    .any(|(a, b)| (a - b).abs() > 1e-4),
                "the Amount edit must change the release"
            );
        }
    }
    for (channel, actual) in heard.iter().enumerate() {
        assert_eq!(actual.len(), 40 * BLOCK);
        for (frame, (sample, target)) in actual.iter().zip(&expected[channel]).enumerate() {
            assert!(
                (sample - target).abs() <= 1e-6,
                "{case:?} channel {channel}, frame {frame}"
            );
        }
        assert!(
            actual[split..]
                .iter()
                .zip(&held[channel][split..])
                .any(|(a, b)| (a - b).abs() > 1e-4),
            "fixed release must differ"
        );
    }
}

#[kithara::test(tokio, platform = all)]
async fn mismatched_slot_declarations_fail_rack_preparation() {
    let m = Some(FxParamMapping::Linear);
    let d2 = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, m).expect("d2");
    let d4 = FxParamDescriptor::checked(0.0..=4.0, FxParamUnit::Ratio, m).expect("d4");
    let step = FxParamDescriptor::checked(0.0..=3.0, FxParamUnit::Frames, None).expect("s");
    let count_bad = fx_slot_with_params(
        vec![FxSlotParam::checked(d2.clone(), 1.0).expect("p")],
        || Box::new(Loud),
    );
    let ps = [d2, step.clone()];
    let domain_bad = fx_slot_with_params(
        vec![
            FxSlotParam::checked(d4, 1.0).expect("wrong"),
            FxSlotParam::checked(step, 1.0).expect("step"),
        ],
        move || Box::new(SlotScale(ps.clone(), 1.0)),
    );
    let cases = [
        (vec![count_bad], 0),
        (vec![fx_slot(|| Box::new(Loud)), domain_bad], 1),
    ];
    for (rack, want_slot) in cases {
        let cfg = HostConfig::offline(pools()).fx_rack(rack).build();
        let host = OfflineHostHarness::new(cfg).await.expect("host");
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
        let prep = ResourcePrep::builder().worker(worker).build();
        let deck = Queue::new(QueueConfig::builder().prep(prep).build());
        assert!(matches!(
            host.insert(deck).await,
            Err(PlayError::Fx(FxPrepareError::ParameterMismatch { slot })) if slot == want_slot
        ));
        host.with(|inner| assert!(inner.is_empty())).await;
        host.close().await;
    }
}

#[kithara::test(tokio, platform = all)]
async fn chorus_slot_jumps_stay_click_free_on_send_and_insert_routes() {
    let b = NonZeroU32::new(64).expect("b");
    let q = NonZeroUsize::try_from(b).expect("q");
    for route in [RouteKnob::MIN, RouteKnob::MAX] {
        let chorus = ChorusConfig::builder()
            .base_delay(BaseDelay::MIN)
            .depth(Depth::MIN)
            .build();
        let warp = WarpConfig::builder().render_quantum_frames(q).build();
        let opts = OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .output_block_frames(b)
            .warp(warp)
            .build();
        let rack: Vec<FxSlot> = vec![Arc::new(chorus)];
        let p = OfflinePlayer::with_fx_rack(rack, opts, SAMPLE_RATE).await;
        let src = asset_source(&assets::metronome_sine_wav_half()).into();
        let h = play_source(p, src).await;
        set_fx(&h, route_to(0, route)).await;
        let _ = h.render(4_096).await;
        set_slot(&h, When::At(frame_after(&h, 128)), 0.0175).await;
        let mut pcm = h.render(1_525).await;
        let min_delay = f64::from(BaseDelay::MIN);
        set_slot(&h, When::At(frame_after(&h, 128)), min_delay).await;
        pcm.extend(h.render(2_048).await);
        for (ch, plane) in [left(&pcm), right(&pcm)].into_iter().enumerate() {
            assert!(
                plane.iter().any(|s| s.abs() > 0.2),
                "route {route:?} ch {ch} silent"
            );
            let max_step = plane
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0_f32, f32::max);
            assert!(
                max_step <= 0.12,
                "route {route:?} ch {ch} clicked: max step {max_step}"
            );
        }
        h.close().await;
    }
}

#[kithara::test(tokio)]
async fn production_fx_rack_four_decks_fit_exact_pool_reserve_up_to_ceiling() {
    let [r192, r768] = [192_000, 768_000].map(|h| NonZeroU32::new(h).expect("hz"));
    let metro = MetronomeConfig::builder().enabled(true).build();
    let set = HostSettings::builder().metronome(metro).build();
    let r0 = set.sample_rate();
    let rack_bytes = |mr| {
        let reg = pools_with_budget(usize::MAX);
        let r = production_fx_rack::<TestPools>(r0, mr);
        let prep_s = |s: &FxSlot| s.prepare(r0, mr, &reg).expect("p");
        let _h: Vec<_> = r.iter().map(prep_s).collect();
        reg.stats().allocated_bytes
    };
    let (fx_192k, fx_768k) = (5 * rack_bytes(r192), 5 * rack_bytes(r768));
    assert!(
        fx_192k < fx_768k && fx_192k <= 48 * 1024 * 1024 && fx_768k <= 56 * 1024 * 1024,
        "five racks reserve {fx_192k} bytes at 192 kHz and {fx_768k} bytes at 768 kHz"
    );
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let prep = ResourcePrep::builder().worker(worker).build();
    let q = || Queue::new(QueueConfig::builder().prep(prep.clone()).build());
    for (ceiling, fx) in [(r192, fx_192k), (r768, fx_768k)] {
        let out_reg = pools_with_budget(usize::MAX);
        let cfg = |reg, rack| {
            HostConfig::offline(reg)
                .fx_rack(rack)
                .max_sample_rate(ceiling)
                .settings(set)
                .build()
        };
        let c0 = cfg(out_reg.clone(), Vec::new());
        let base = OfflineHostHarness::new(c0).await.expect("b");
        let b0 = base.insert(q()).await.expect("b0");
        let live_exact = out_reg.stats().allocated_bytes + fx;
        base.render(512).await;
        let render_exact = out_reg.stats().allocated_bytes + fx;
        drop(b0);
        base.close().await;
        for (lim, want) in [(live_exact - 1, 3), (render_exact, 4)] {
            let reg = pools_with_budget(lim);
            let c = cfg(reg.clone(), production_fx_rack(r0, ceiling));
            let host = OfflineHostHarness::new(c).await.expect("h");
            let mut decks = Vec::new();
            for _ in 0..want {
                decks.push(host.insert(q()).await.expect("d"));
            }
            if want == 3 {
                assert!(matches!(host.insert(q()).await, Err(PlayError::Fx(_))));
            } else {
                for rate in [r0, ceiling] {
                    host.set_sample_rate(rate).await.expect("rate");
                    host.render(512).await;
                    assert_eq!(reg.stats().allocated_bytes, render_exact);
                }
            }
            drop(decks);
            host.close().await;
        }
    }
}
