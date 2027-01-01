use std::{
    num::NonZeroU32,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    task::Waker,
};

use kithara_bufpool::PoolRegion;
use kithara_command::When;
use kithara_host::{DeckId, HostOwner};
use kithara_play::{
    DeckControl, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, PreparedSource,
    SourceBinding, SourceGeneration, SourceLayout, SourceLifetime, SourceRequest, StreamShape,
    TrackCommand, TrackReceipt,
};
use kithara_render::rt::{DeckMixerConfig, DeckSource};
use kithara_signal::SessionFrame;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use kithara_warp::RenderContext;

use super::{
    fixtures::{Command, Control, Rig, deck, jumps, load, position, sounding, trajectory},
    host_fixture::{Host, Probe, finish, host, register, register_ordinary, tempo},
};
use crate::{LinkedHostDeck, LinkedPlayer, SyncStatus, TempoTrajectory};

struct FixtureSource;

impl DeckSource for FixtureSource {
    fn release_notes(&mut self, _at: SessionFrame) {}

    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        _context: Option<&RenderContext<'_>>,
        _bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        bus[0][range.clone()].fill(0.25);
        bus[1][range].fill(0.25);
        true
    }
}

#[derive(Default)]
struct Instrument {
    binding: SourceBinding,
    log: Arc<AtomicU32>,
}

struct InstrumentControl {
    lifetime: SourceLifetime,
}

impl InstrumentControl {
    fn seek(&self) -> Result<(), PlayError> {
        self.lifetime.check()?;
        Err(PlayError::Unsupported)
    }
}

impl DeckControl for Instrument {
    type Control = InstrumentControl;

    fn control(&self) -> Self::Control {
        InstrumentControl {
            lifetime: self.binding.lifetime(),
        }
    }
}

impl HostedDeck<TestPools> for Instrument {
    fn accept_tempo(&mut self, _trajectory: &TempoTrajectory) {
        self.log.fetch_add(1, Ordering::Relaxed);
    }

    fn close(&mut self, _out: &mut Outbox<'_>) -> Result<(), PlayError> {
        Ok(())
    }

    fn drain(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}
    fn hold(&mut self, _waker: Waker) {}

    fn mixer_config(&self) -> DeckMixerConfig {
        DeckMixerConfig::builder().slots(0usize).build()
    }

    fn prepare_source(
        &mut self,
        _shape: StreamShape,
        _pools: &PoolRegion<TestPools>,
    ) -> Result<Option<PreparedSource>, PlayError> {
        Ok(Some(PreparedSource {
            layout: SourceLayout::default(),
            source: Box::new(FixtureSource),
        }))
    }

    fn release(&mut self) {}
    fn settle(&mut self, _receipt: TrackReceipt<'_>, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn source_binding(&mut self) -> Option<&mut SourceBinding> {
        Some(&mut self.binding)
    }

    fn tick(&mut self, _pass: DeckPass<'_>, _out: &mut Outbox<'_>) {}

    fn wants_output(&self) -> bool {
        false
    }

    fn worker(&self) -> Option<&PlayWorker<TestPools>> {
        None
    }
}

fn mixed() -> (Host, Control, Probe, DeckId, Vec<Arc<AtomicU32>>) {
    let (mut host, _) = host();
    let (deck, control, _, _) = sounding();
    let (id, probe) = register(&mut host, deck, &control);
    let instruments = [Instrument::default(), Instrument::default()];
    let logs = instruments
        .iter()
        .map(|instrument| instrument.log.clone())
        .collect();
    for instrument in instruments {
        register_ordinary(&mut host, instrument);
    }
    (host, control, probe, id, logs)
}

#[kithara::test]
fn unlinked_instruments_forward_preparation_without_retime() {
    let instrument = Instrument::default();
    let control = instrument.control();
    let mut deck = LinkedHostDeck::Ordinary(Box::new(instrument));
    let block = NonZeroU32::new(128).expect("block frames");
    let shape = StreamShape::new(block, NonZeroU32::new(48_000).expect("rate"));
    HostedDeck::prepare_source(&mut deck, shape, &pools())
        .expect("ordinary preparation")
        .expect("instrument source");
    let (request, _completion) = SourceRequest::new(SourceGeneration::INITIAL, When::Next);
    let binding = HostedDeck::source_binding(&mut deck).expect("instrument binding");
    binding.stage(request).expect("staged request");
    assert!(matches!(control.seek(), Err(PlayError::Unsupported)));
    binding.retire();
    assert!(matches!(control.seek(), Err(PlayError::StaleGeneration)));
    assert!(
        HostedDeck::source_binding(&mut deck)
            .expect("deck identity")
            .take_request()
            .is_some()
    );
}

#[kithara::test]
fn confirmed_player_sync_and_two_ordinary_instruments_follow_tempo() {
    let (mut host, control, _, _, logs) = mixed();
    tempo(&mut host, 180.0, 48_000).expect("tempo reaches the synced player");
    assert!(control.commands().iter().any(|(_, command)| matches!(
        command,
        Command::Speed(_, When::At(at)) if *at == SessionFrame::new(48_000)
    )));
    assert!(logs.iter().all(|log| log.load(Ordering::Relaxed) == 0));
    finish(&mut host);
    assert!(logs.iter().all(|log| log.load(Ordering::Relaxed) == 2));
}

#[kithara::test]
fn player_seek_does_not_retime_ordinary_instruments() {
    let (mut host, control, probe, id, logs) = mixed();
    probe.send(TrackCommand::Seek {
        to: position(48_000),
    });
    host.with_deck(id, &mut |deck, out, pass| deck.drain(pass, out))
        .expect("seek drained");
    assert!(!jumps(&control).is_empty());
    assert!(logs.iter().all(|log| log.load(Ordering::Relaxed) == 0));
}

#[kithara::test]
fn gridless_player_does_not_gain_sync_from_shared_routing() {
    let (mut host, _) = host();
    let (mut deck, _control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    let seq = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, seq, 0);
    let _requested = rig
        .run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("request");
    let (_, probe) = register(&mut host, deck, &_control);
    let instrument = Instrument::default();
    let log = instrument.log.clone();
    register_ordinary(&mut host, instrument);
    tempo(&mut host, 180.0, 48_000).expect("tempo");
    finish(&mut host);
    let waiting = || probe.read(|observation| observation.snapshot.sync);
    let anchored = probe.trajectory().anchor_at(SessionFrame::new(48_000));
    assert_eq!(anchored.target_beats_per_second(), 3.0);
    assert!(matches!(waiting(), SyncStatus::WaitingForGrid { .. }));
    assert_eq!(log.load(Ordering::Relaxed), 2);
}
