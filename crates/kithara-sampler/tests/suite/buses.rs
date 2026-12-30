use kithara_command::Outcome;
use kithara_platform::time::Duration;
use kithara_sampler::{
    Adsr, BusId, Clip, Command, Refusal, RenderError, Sampler, SamplerConfig, SamplerControl,
    SamplerError, SamplerRender, SlotConfig, SlotId, Start, VoiceId, Voices,
};
use kithara_signal::{OutputContext, SessionFrame};
use kithara_test_utils::kithara;

use super::{
    support::{RATE, applied_at, bits, count, hz, mono_clip, output},
    voices::refused,
};

const STAGE: Duration = Duration::from_nanos(83_333);
const RAMP16: [f32; 16] = [
    1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0,
];

fn cfg(voices: usize, buses: usize) -> SamplerConfig {
    SamplerConfig::builder()
        .voices(count(voices))
        .buses(count(buses))
        .slots(count(2))
        .commands(count(16))
        .horizon(count(64))
        .build()
}

fn fade() -> Adsr {
    Adsr::builder().release(STAGE).build()
}

struct BusRig {
    applied: OutputContext,
    control: SamplerControl,
    render: SamplerRender,
}

impl BusRig {
    fn bus(&self, index: usize) -> BusId {
        self.control.bus(index).expect("bus")
    }

    fn last_outcome(&mut self) -> Outcome<Voices> {
        self.control.receipts().last().expect("receipt").into()
    }

    fn next(&mut self, commands: Vec<Command>) {
        self.control.submit_next(commands).expect("next");
    }

    fn open(config: SamplerConfig, clip: Clip) -> Self {
        let (mut control, render) = Sampler::new(config).expect("sampler").split();
        control
            .submit_next(vec![Command::Bind {
                slot: SlotId(0),
                backing: Some(clip.into()),
            }])
            .expect("bind");
        Self {
            control,
            render,
            applied: output(0, 0, 0),
        }
    }

    fn render(&mut self, frames: usize) -> Vec<Vec<f32>> {
        let buses = self.render.bus_count();
        let start: i64 = self.applied.output_frames().end.into();
        let block = output(0, start, frames);
        let mut planes = vec![vec![f32::NAN; frames]; buses * 2];
        {
            let mut refs: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
            self.render
                .render_buses(&block, &mut refs)
                .expect("render buses");
        }
        self.applied = block;
        planes
    }

    fn start(&mut self, at: i64, start: Start) -> VoiceId {
        self.control
            .trigger_at(&self.applied, SessionFrame::new(at), start)
            .expect("start")
            .0
    }
}

fn pair(planes: &[Vec<f32>], bus: usize) -> (&[f32], &[f32]) {
    (&planes[bus * 2], &planes[bus * 2 + 1])
}

fn silent(planes: &[Vec<f32>], bus: usize) -> bool {
    pair(planes, bus).0.iter().all(|&s| s == 0.0) && pair(planes, bus).1.iter().all(|&s| s == 0.0)
}

#[kithara::test]
fn four_destinations_share_one_backing_and_advance_once() {
    let mut rig = BusRig::open(cfg(4, 4), mono_clip(&RAMP16, hz(RATE)));
    let starts = [(0, 0, 1.0), (1, 1, 0.5), (2, 2, 0.25), (0, 3, 2.0)];
    for (at, bus, gain) in starts {
        rig.start(
            at,
            Start::new(SlotId(0)).with_bus(rig.bus(bus)).with_gain(gain),
        );
    }
    let out = rig.render(8);
    let want = [
        [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0],
        [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5],
        [0.0, 0.0, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5],
        [2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0],
    ];
    for (bus, expected) in want.iter().enumerate() {
        assert_eq!(pair(&out, bus), (expected.as_slice(), expected.as_slice()));
    }
    let outcomes: Vec<Outcome<Voices>> = rig.control.receipts().map(Into::into).collect();
    assert_eq!(outcomes.len(), 5);
    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, Outcome::Applied { .. }))
    );
    assert_eq!(rig.render.bus_count(), 4);
    assert_eq!(rig.control.buses().len(), 4);
}

#[kithara::test]
fn releasing_the_direct_voice_leaves_the_strip_voice() {
    let mut rig = BusRig::open(cfg(2, 2), mono_clip(&[1.0; 32], hz(RATE)));
    let direct = rig.start(
        0,
        Start::new(SlotId(0)).with_bus(rig.bus(0)).with_adsr(fade()),
    );
    rig.start(
        0,
        Start::new(SlotId(0)).with_bus(rig.bus(1)).with_adsr(fade()),
    );
    let hold = rig.render(4);
    assert_eq!(pair(&hold, 0).0, [1.0; 4]);
    assert_eq!(pair(&hold, 1).0, [1.0; 4]);
    assert_eq!(rig.render.active_voices(), 2);
    let _ = rig.control.receipts().count();
    rig.next(vec![Command::Release(direct)]);
    rig.control
        .trigger_next(Start::new(SlotId(0)).with_bus(rig.bus(0)))
        .expect("submit");
    let released = rig.render(2);
    assert_eq!(pair(&released, 0).0, [0.75, 0.5]);
    assert_eq!(pair(&released, 1).0, [1.0, 1.0]);
    assert_eq!(rig.render.active_voices(), 2);
    let outcomes: Vec<Outcome<Voices>> = rig.control.receipts().map(Into::into).collect();
    assert_eq!(outcomes[0], applied_at(4));
    assert_eq!(outcomes[1], refused(Refusal::Voices));
}

#[kithara::test]
fn omitted_bus_matches_single_output_and_multi_bus_refuses_fold() {
    let run = |sizes: &[usize]| {
        let clip = mono_clip(&RAMP16, hz(RATE));
        let (mut control, mut render) = Sampler::new(cfg(2, 1)).expect("sampler").split();
        control
            .submit_next(vec![Command::Bind {
                slot: SlotId(0),
                backing: Some(clip.into()),
            }])
            .expect("bind");
        let applied = output(0, 0, 0);
        control
            .trigger_at(&applied, SessionFrame::new(0), Start::new(SlotId(0)))
            .expect("start");
        let mut pcm = Vec::new();
        let mut cursor = 0;
        for &frames in sizes {
            let block = output(0, cursor, frames);
            let mut out = vec![0.0; frames];
            render
                .render(&block, &mut [out.as_mut_slice()])
                .expect("single");
            pcm.extend(out);
            cursor += i64::try_from(frames).expect("frames");
        }
        let outcomes: Vec<Outcome<Voices>> = control.receipts().map(Into::into).collect();
        (pcm, outcomes)
    };
    let (one, one_out) = run(&[16]);
    let (many, many_out) = run(&[3, 5, 1, 7]);
    assert_eq!(bits(&one), bits(&many));
    assert_eq!(one, RAMP16);
    assert_eq!(one_out, many_out);
    let clip = mono_clip(&RAMP16, hz(RATE));
    let (mut control, mut render) = Sampler::new(cfg(1, 2)).expect("multi").split();
    control
        .submit_next(vec![
            Command::Bind {
                slot: SlotId(0),
                backing: Some(clip.into()),
            },
            Command::Start(Start::new(SlotId(0))),
        ])
        .expect("start");
    let block = output(0, 0, 4);
    let mut left = [f32::NAN; 4];
    let mut right = [f32::NAN; 4];
    let folded = render.render(&block, &mut [left.as_mut_slice(), right.as_mut_slice()]);
    assert_eq!(
        folded,
        Err(RenderError::Buses {
            buses: 2,
            planes: 2
        })
    );
    assert!(left.iter().chain(right.iter()).all(|s| s.is_nan()));
    let mixed = render.mix_into(&block, &mut [left.as_mut_slice()]);
    assert_eq!(
        mixed,
        Err(RenderError::Buses {
            buses: 2,
            planes: 1
        })
    );
    assert!(left.iter().all(|s| s.is_nan()));
    let mut planes_buf = [vec![0.0; 4], vec![0.0; 4], vec![0.0; 4], vec![0.0; 4]];
    let mut planes: Vec<&mut [f32]> = planes_buf.iter_mut().map(Vec::as_mut_slice).collect();
    render.render_buses(&block, &mut planes).expect("buses");
    assert_eq!(&planes_buf[0], &[1.0, 2.0, 3.0, 4.0]);
    assert_eq!(&planes_buf[1], &[1.0, 2.0, 3.0, 4.0]);
    assert!(planes_buf[2].iter().all(|&s| s == 0.0));
}

#[kithara::test]
fn full_pool_refuses_release_plus_start_on_another_bus() {
    for adsr in [Adsr::default(), fade()] {
        for order in [false, true] {
            let mut rig = BusRig::open(cfg(1, 2), mono_clip(&RAMP16, hz(RATE)));
            let id = rig.start(
                0,
                Start::new(SlotId(0)).with_bus(rig.bus(0)).with_adsr(adsr),
            );
            let first = rig.render(1);
            assert_eq!(pair(&first, 0).0, [1.0]);
            let start = Command::Start(Start::new(SlotId(0)).with_bus(rig.bus(1)));
            let release = Command::Release(id);
            let batch = if order {
                vec![start, release]
            } else {
                vec![release, start]
            };
            rig.next(batch);
            let next = rig.render(3);
            assert_eq!(pair(&next, 0).0, [2.0, 3.0, 4.0]);
            assert!(silent(&next, 1));
            assert_eq!(rig.last_outcome(), refused(Refusal::Voices));
            assert_eq!(rig.render.active_voices(), 1);
        }
    }
}

#[kithara::test]
fn foreign_bus_refuses_the_whole_batch() {
    let retired = {
        let other = Sampler::new(cfg(1, 2)).expect("other");
        other.bus(0).expect("retired")
    };
    let high = Sampler::new(cfg(1, 7)).expect("wide").bus(6).expect("high");
    let mut rig = BusRig::open(cfg(2, 2), mono_clip(&RAMP16, hz(RATE)));
    let live = rig.start(0, Start::new(SlotId(0)).with_bus(rig.bus(0)));
    rig.render(1);
    rig.next(vec![
        Command::Start(Start::new(SlotId(0)).with_bus(rig.bus(1))),
        Command::Start(Start::new(SlotId(0)).with_bus(retired)),
    ]);
    let blocked = rig.render(3);
    assert_eq!(pair(&blocked, 0).0, [2.0, 3.0, 4.0]);
    assert!(silent(&blocked, 1));
    assert_eq!(rig.last_outcome(), refused(Refusal::Bus(retired)));
    rig.next(vec![
        Command::Release(live),
        Command::Start(Start::new(SlotId(0)).with_bus(high)),
    ]);
    let kept = rig.render(2);
    assert_eq!(pair(&kept, 0).0, [5.0, 6.0]);
    assert!(silent(&kept, 1));
    assert_eq!(rig.last_outcome(), refused(Refusal::Bus(high)));
    assert_eq!(rig.render.active_voices(), 1);
}

#[kithara::test]
fn slot_bus_defaults_start_override_and_foreign_slot_refuse() {
    let clip = mono_clip(&RAMP16, hz(RATE));
    let foreign = Sampler::new(cfg(1, 2))
        .expect("foreign")
        .bus(0)
        .expect("id");
    let bad = SlotConfig::new(clip.clone()).with_bus(foreign);
    let config = SamplerConfig::builder()
        .voices(count(2))
        .buses(count(2))
        .initial_slots(vec![Some(bad.clone())])
        .build();
    assert!(matches!(
        Sampler::new(config),
        Err(SamplerError::Slot {
            reason: Refusal::Bus(id),
            ..
        }) if id == foreign
    ));
    let sampler = Sampler::new(cfg(2, 2)).expect("owner");
    let bus0 = sampler.bus(0).expect("bus0");
    let bus1 = sampler.bus(1).expect("bus1");
    let (mut control, render) = sampler.split();
    control
        .submit_next(vec![Command::Bind {
            slot: SlotId(0),
            backing: Some(SlotConfig::new(clip).with_bus(bus1)),
        }])
        .expect("bind");
    let mut rig = BusRig {
        control,
        render,
        applied: output(0, 0, 0),
    };
    rig.start(0, Start::new(SlotId(0)));
    let inherited = rig.render(4);
    assert!(silent(&inherited, 0));
    assert_eq!(pair(&inherited, 1).0, [1.0, 2.0, 3.0, 4.0]);
    rig.start(4, Start::new(SlotId(0)).with_bus(bus0));
    let overridden = rig.render(4);
    assert_eq!(pair(&overridden, 0).0, [1.0, 2.0, 3.0, 4.0]);
    assert_eq!(pair(&overridden, 1).0, [5.0, 6.0, 7.0, 8.0]);
    rig.next(vec![Command::Bind {
        slot: SlotId(1),
        backing: Some(bad.clone()),
    }]);
    rig.render(1);
    assert_eq!(rig.last_outcome(), refused(Refusal::Bus(foreign)));
    rig.next(vec![Command::SetSlot {
        slot: SlotId(0),
        config: Some(bad),
    }]);
    rig.render(1);
    assert_eq!(rig.last_outcome(), refused(Refusal::Bus(foreign)));
}

#[kithara::test]
fn bus_counts_two_five_seven_and_thirty_two_route_and_thirty_three_refuses() {
    for buses in [2, 5, 7, 32] {
        let mut rig = BusRig::open(cfg(1, buses), mono_clip(&RAMP16, hz(RATE)));
        assert_eq!(rig.control.buses().len(), buses);
        assert_eq!(rig.control.bus(buses), None);
        let last = rig.bus(buses - 1);
        assert_eq!(last.index(), buses - 1);
        rig.start(0, Start::new(SlotId(0)).with_bus(last));
        let out = rig.render(4);
        for bus in 0..buses - 1 {
            assert!(silent(&out, bus));
        }
        assert_eq!(pair(&out, buses - 1).0, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(pair(&out, buses - 1).1, [1.0, 2.0, 3.0, 4.0]);
    }
    assert!(matches!(
        Sampler::new(cfg(1, 33)),
        Err(SamplerError::Buses {
            requested: 33,
            max: 32
        })
    ));
    let drone_pools = kithara_test_utils::bufpool::pools();
    assert!(matches!(
        Sampler::with_drones(cfg(1, 33), 1, &drone_pools),
        Err(SamplerError::Buses {
            requested: 33,
            max: 32
        })
    ));
    let config = SamplerConfig::builder()
        .buses(count(2))
        .max_channels(1)
        .build();
    assert!(matches!(Sampler::new(config), Err(SamplerError::Channels)));
}

#[kithara::test]
fn mix_into_buses_accumulates_active_buses_and_preserves_untouched_sentinels() {
    let mut rig = BusRig::open(cfg(2, 3), mono_clip(&RAMP16, hz(RATE)));
    rig.start(0, Start::new(SlotId(0)).with_bus(rig.bus(0)).with_gain(1.0));
    rig.start(0, Start::new(SlotId(0)).with_bus(rig.bus(2)).with_gain(0.5));
    let baseline: Vec<Vec<f32>> = (0_u8..6)
        .map(|plane| {
            let base = (f32::from(plane) + 1.0) * 100.0;
            (0_u8..6).map(|frame| base + f32::from(frame)).collect()
        })
        .collect();
    let mut planes = baseline.clone();
    let block = output(0, 0, 4);
    {
        let mut refs: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        let report = rig.render.mix_into_buses(&block, &mut refs).expect("mix");
        assert_eq!(report.active_voices(), 2);
    }
    for ch in 0..2 {
        assert_eq!(
            &planes[ch][..4],
            &[
                baseline[ch][0] + 1.0,
                baseline[ch][1] + 2.0,
                baseline[ch][2] + 3.0,
                baseline[ch][3] + 4.0,
            ]
        );
        assert_eq!(&planes[ch][4..], &baseline[ch][4..]);
        assert_eq!(planes[2 + ch], baseline[2 + ch]);
        assert_eq!(
            &planes[4 + ch][..4],
            &[
                baseline[4 + ch][0] + 0.5,
                baseline[4 + ch][1] + 1.0,
                baseline[4 + ch][2] + 1.5,
                baseline[4 + ch][3] + 2.0,
            ]
        );
        assert_eq!(&planes[4 + ch][4..], &baseline[4 + ch][4..]);
    }
}
