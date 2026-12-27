use std::num::NonZeroU32;

use kithara::{
    command::{Seq, When},
    platform::sync::mpsc::Sender,
    play::{
        Bound, DeckPart, Outbox, PlayError, Player, PlayerConfig, PlayerFactory, PlayerImpl,
        Position, SeekBatch, Settled, Track, TrackCommand, TrackFactory, TrackReceipt,
        TrackSettings, TrackSettingsChange, TrackSnapshot,
    },
    render::LaneFrame,
    signal::SessionFrame,
    sync::SpeedCurve,
};

pub(super) struct Applied {
    pub revision: u64,
    pub at: LaneFrame,
    pub latency: usize,
}

pub(super) struct Factory(pub Sender<Applied>);

impl TrackFactory for Factory {
    type Track = Observed;

    fn track(&self, config: PlayerConfig) -> Result<Self::Track, PlayError> {
        Ok(Observed {
            inner: PlayerFactory.track(config)?,
            applied: self.0.clone(),
        })
    }
}

pub(super) struct Observed {
    inner: PlayerImpl,
    applied: Sender<Applied>,
}

impl Player for Observed {
    type Command = TrackCommand;
    type Snapshot = TrackSnapshot;

    delegate::delegate! {
        to self.inner {
            fn apply(&mut self, command: TrackCommand, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError>;
            fn entry(&self, bound: Bound) -> Option<SessionFrame>;
            fn settle(&mut self, receipt: TrackReceipt<'_>, out: &mut Outbox<'_>) -> Settled;
            fn tick(&mut self, now: SessionFrame, out: &mut Outbox<'_>);
            fn snapshot(&self) -> TrackSnapshot;
        }
    }
}

impl Track for Observed {
    fn lane_receipt(&mut self) -> Option<Settled<LaneFrame>> {
        let receipt = self.inner.lane_receipt()?;
        if let Settled::Applied { seq, at } = &receipt {
            self.applied
                .send(Applied {
                    revision: seq.get(),
                    at: *at,
                    latency: self.inner.snapshot().engine_latency.get(),
                })
                .expect("capture holds the receipt receiver");
        }
        Some(receipt)
    }

    delegate::delegate! {
        to self.inner {
            fn admit(&mut self, change: TrackSettingsChange, at: When<SessionFrame>, out: &Outbox<'_>) -> Result<Option<usize>, PlayError>;
            fn cue(&mut self, position: Position, speed: SpeedCurve, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError>;
            fn finish_group(&mut self, result: Result<Seq, &mut Vec<DeckPart>>);
            fn planned(&self, at: SessionFrame, sample_rate: NonZeroU32) -> Result<(Position, f64), PlayError>;
            fn planned_end(&self, sample_rate: NonZeroU32) -> Result<Option<SessionFrame>, PlayError>;
            fn planned_law(&self, at: SessionFrame) -> Result<SpeedCurve, PlayError>;
            fn prepare_entry(&mut self, at: SessionFrame, out: &mut Outbox<'_>) -> Result<bool, PlayError>;
            fn prepared_speed(&self) -> Option<&SpeedCurve>;
            fn projected(&self) -> TrackSettings;
            fn seek(&mut self, to: Position, out: &mut Outbox<'_>) -> Result<Option<SeekBatch>, PlayError>;
            fn seek_applied(&mut self, seq: Seq) -> Option<bool>;
            fn source_closed(&self) -> bool;
            fn source_request(&self) -> Option<Seq>;
            fn wants_output(&self) -> bool;
        }
    }
}
