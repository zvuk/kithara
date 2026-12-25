use kithara::{
    audio::{AudioEvent, DecoderEvent},
    events::TrackId,
    play::{EngineEvent, PlayerEvent, SessionEvent},
    queue::QueueEvent,
};
use kithara_events::{Event, EventSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Event)]
pub(crate) enum DeckSignalEvent {
    SourceCommitted(TrackId),
    SourceRestored(TrackId),
}

#[derive(Clone, Debug, EventSet)]
#[non_exhaustive]
pub(crate) enum AnalysisEvent {
    Queue(QueueEvent),
    Player(PlayerEvent),
    Engine(EngineEvent),
    Session(SessionEvent),
    Decoder(DecoderEvent),
    Audio(AudioEvent),
    Signal(DeckSignalEvent),
}
