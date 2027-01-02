#![forbid(unsafe_code)]

use std::{
    future::{Future, pending},
    num::{NonZeroU16, NonZeroU32},
    pin::pin,
    task::{Context, Poll, Waker},
};

use kithara_command::{ChannelConfig, Inbox, channel};
use kithara_platform::{
    sync::{Arc, mpsc},
    time::Duration,
};
use kithara_play::{
    DeckMixerConfig, DeckPass, DeckProtocol, DeckSnapshot, LoadRefusal, OpenRequest, OpenedTrack,
    Outbox, PlayWorker, PlayWorkerConfig, Player, Position, ResourceLane, ResourceOpen,
    ResourcePrep, ServiceClass, SessionOutputView, TrackReceipt,
};
use kithara_queue::{Queue, QueueCommand, QueueConfig, TrackId, TrackSource, TrackStatus};
use kithara_render::{
    Dispatched, DispatcherCommand, LaneProtocol, LaneTask, Open, OpenedPcm, PcmPacket,
    mock::{PacketRing, chunk, loaded},
};
use kithara_signal::{AudioSpec, FrameCount, SegmentId, SessionFrame};
use kithara_sync::{SessionBeat, Tempo, TempoStep, TempoTrajectory};
use kithara_test_utils::bufpool::{TestPools, pools};
use kithara_worker::{Task, TickResult};

struct Lane {
    _inbox: Inbox<LaneProtocol>,
    _packets: PacketRing,
}

impl Task for Lane {
    fn tick(&mut self) -> TickResult {
        TickResult::Waiting
    }
}

impl LaneTask for Lane {
    fn poll_commands(&mut self, _: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }

    fn preload_status(&mut self) -> Result<bool, LoadRefusal> {
        Ok(true)
    }

    fn set_priority(&mut self, _: ServiceClass) {}
}

async fn open(request: OpenRequest<TestPools>) -> ResourceOpen {
    if request.position != Position::ZERO {
        return pending().await;
    }
    let spec = AudioSpec::stereo(request.rate);
    let mut packets = PacketRing::new(spec, Duration::from_secs(3), 2);
    packets.push(PcmPacket::Chunk(Box::new(chunk(
        spec,
        SegmentId::FIRST,
        0,
        0,
        &[0.25; 16],
    ))));
    let pcm = OpenedPcm {
        receiver: packets.receiver.take().expect("new ring has a receiver"),
        playhead: packets.playhead(),
        metadata: Default::default(),
        abr: None,
    };
    let lane = Lane {
        _inbox: request.inbox,
        _packets: packets,
    };
    Ok((
        OpenedTrack::new(pcm, Arc::from("pcm")),
        ResourceLane::new(lane, Some(request.cancel), None),
        FrameCount::new(0),
    ))
}

fn main() {
    let rate = NonZeroU32::new(44_100).expect("positive rate");
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
    let prep = ResourcePrep::builder().worker(worker).build();
    let mixer = DeckMixerConfig::default();
    let mut queue = Queue::new(QueueConfig::builder().prep(prep).mixer(mixer).build());
    let (mut deck, _deck_inbox) = channel::<DeckProtocol>(
        ChannelConfig::builder()
            .targets(mixer.slots().get())
            .build(),
    );
    let (mut dispatcher, mut opens) = channel(ChannelConfig::builder().build());
    let pass = DeckPass {
        mix: mixer.mix(),
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &SessionOutputView::new(rate).get(),
        deck: &DeckSnapshot::new(mixer.slots(), mixer.eq_bands()),
        tempo_revision: None,
        planned_tempo: &TempoTrajectory::new(
            TempoStep {
                frame: SessionFrame::new(0),
                beat: SessionBeat::default(),
                tempo: Tempo::default(),
            },
            NonZeroU16::new(4).expect("positive beats per bar"),
            rate,
        ),
    };
    let (tx, rx) = mpsc::channel();
    let source = TrackSource::Opener {
        name: Arc::from("pcm"),
        open: Arc::new(move |request: OpenRequest<TestPools>| {
            tx.send((
                request.bus.id(),
                request.cancel.clone(),
                request.position,
                request.rate,
            ))
            .expect("observer present");
            Box::pin(open(request))
        }),
    };
    let first = TrackId::allocate();
    let second = TrackId::allocate();
    let offset = Position::from_secs(1);
    for (id, position) in [(first, Position::ZERO), (second, offset)] {
        let command = QueueCommand::Append {
            id,
            position,
            source: source.clone(),
        };
        Player::apply(
            &mut queue,
            command,
            &mut Outbox::new(&mut deck, &mut dispatcher).in_pass(pass),
        )
        .expect("append");
        assert_eq!(
            queue.track(id).expect("appended").status,
            TrackStatus::Loading
        );
    }
    assert!(rx.try_recv().is_err());
    opens.drain();
    let mut cx = Context::from_waker(Waker::noop());
    let mut due = opens.next_due((), 1).expect("first dispatch");
    let DispatcherCommand::Load(request) = due.commands_mut().pop().expect("load") else {
        panic!("expected load")
    };
    let mut future = pin!(
        request
            .item
            .open(request.position, request.start, request.inbox)
    );
    let Poll::Ready(Ok((opened, lane, _))) = future.as_mut().poll(&mut cx) else {
        panic!("expected PCM")
    };
    let (bus, token, position, actual_rate) = rx.try_recv().expect("first open");
    assert_eq!((position, actual_rate), (Position::ZERO, rate));
    assert_eq!(opened.pcm.next_chunk_info().expect("PCM packet").frames, 8);
    let seq = due.seq();
    due.apply(Dispatched::Loaded(loaded(seq, opened)));
    let receipt = dispatcher.receipts().next().expect("load receipt");
    let _ = Player::settle(
        &mut queue,
        TrackReceipt::Loaded(receipt),
        &mut Outbox::new(&mut deck, &mut dispatcher).in_pass(pass),
    );
    assert_eq!(
        queue.track(first).expect("loaded").status,
        TrackStatus::Loaded
    );
    assert!(!token.is_cancelled());

    let mut due = opens.next_due((), 1).expect("second dispatch");
    let DispatcherCommand::Load(request) = due.commands_mut().pop().expect("load") else {
        panic!("expected load")
    };
    let mut future = pin!(
        request
            .item
            .open(request.position, request.start, request.inbox)
    );
    assert!(future.as_mut().poll(&mut cx).is_pending());
    let (next_bus, next_token, position, _) = rx.try_recv().expect("second open");
    assert_ne!(bus, next_bus);
    assert_eq!(position, offset);
    drop(lane);
    assert!(token.is_cancelled());
    assert!(!next_token.is_cancelled());
    drop(queue);
    assert!(next_token.is_cancelled());
    assert!(matches!(
        future.as_mut().poll(&mut cx),
        Poll::Ready(Err(LoadRefusal::Cancelled))
    ));
    due.refuse(LoadRefusal::Cancelled);
}
