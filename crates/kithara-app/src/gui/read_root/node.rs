use kithara::ui::render::{Node, Scope};

use super::super::{
    audio::AudioNode,
    broadcast::BroadcastNode,
    clock::ClockNode,
    deck::{DeckNode, DecksNode, EngineNode},
    library::{LibraryNode, SourcesNode},
    mix::{MasterNode, MixNode, PlayerNode, RackNode, StripsNode},
    recording::RecordingNode,
    stage::{DeckTempo, TempoNode, VisNode},
    ui::UiNode,
};
use crate::{
    broadcast::Broadcaster,
    engine::DeckSnapshot,
    gui::{app::Kithara, settings::SettingsNode},
};

pub(in crate::gui) struct ReadRoot<'state> {
    broadcast: BroadcastNode<'state>,
    recording: RecordingNode<'state>,
    audio: AudioNode<'state>,
    clock: ClockNode<'state>,
    engine: EngineNode,
    library: LibraryNode<'state>,
    master: MasterNode<'state>,
    mix: MixNode<'state>,
    player: PlayerNode<'state>,
    rack: RackNode,
    mixer: StripsNode<'state>,
    settings: SettingsNode<'state>,
    source: SourcesNode<'state>,
    tempo: TempoNode,
    ui: UiNode<'state>,
    decks: Vec<DeckNode<'state>>,
    vis: VisNode<'state>,
}

impl<'state> ReadRoot<'state> {
    pub(in crate::gui) fn new(state: &'state Kithara) -> Self {
        let cache = &state.ui.cache;
        let focus = cache.focus_deck();
        let snapshot = &*state.snapshot;

        let decks: Vec<DeckNode<'state>> = snapshot
            .decks
            .iter()
            .filter_map(|deck| {
                let deck_cache = cache.deck(deck.letter)?;
                Some(
                    DeckNode::new(deck, deck_cache, snapshot.eq_mode, deck.letter == focus)
                        .with_text(state.ui.package.text()),
                )
            })
            .collect();
        let engine = EngineNode::new(&decks);

        let tempos: Vec<DeckTempo> = snapshot
            .decks
            .iter()
            .map(|deck| DeckTempo {
                bpm: deck.analysis.bpm,
                focused: deck.letter == focus,
                position: deck.position.max(0.0),
            })
            .collect();

        let session_frame = snapshot
            .decks
            .iter()
            .filter_map(DeckSnapshot::session_frame)
            .max();

        Self {
            audio: AudioNode::new(snapshot),
            decks,
            clock: ClockNode::new(
                &cache.master_bpm,
                f64::from(snapshot.host_settings.tempo()),
                session_frame,
            ),
            engine,
            library: LibraryNode::new(&state.library, !Kithara::PICKS_FOLDERS),
            settings: SettingsNode::new(&state.settings, snapshot),
            source: SourcesNode::new(&state.library, &snapshot.track_facts),
            broadcast: BroadcastNode::new(&snapshot.broadcast, Broadcaster::is_available()),
            recording: RecordingNode::new(&snapshot.recording),
            master: MasterNode::new(snapshot),
            mix: MixNode::new(&snapshot.mix, &cache.crossfade_duration),
            mixer: StripsNode::new(snapshot, state.ui.package.skin()),
            rack: RackNode::new(snapshot, cache.rack_slot),
            player: PlayerNode::new(
                &snapshot.mix,
                &snapshot.decks,
                snapshot.host_settings.master_volume(),
            ),
            tempo: TempoNode::new(&tempos),
            vis: VisNode::new(&cache.stage, &tempos),
            ui: UiNode::new(
                cache.layout(),
                &cache.modules,
                &cache.window,
                &state.config_path,
                state.ui.module_states(),
                cache.notice(),
                &cache.open_url,
            ),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a ReadRoot<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let node: Box<dyn Node<'a> + 'a> = match segment {
            "broadcast" => Box::new(&self.broadcast),
            "recording" => Box::new(&self.recording),
            "audio" => Box::new(&self.audio),
            "clock" => Box::new(self.clock),
            "library" => Box::new(&self.library),
            "deck" => Box::new(DecksNode::new(&self.decks)),
            "engine" => Box::new(self.engine),
            "master" => Box::new(&self.master),
            "mix" => Box::new(self.mix),
            "rack" => Box::new(&self.rack),
            "mixer" => Box::new(self.mixer),
            "player" => Box::new(self.player),
            "settings" => Box::new(&self.settings),
            "source" => Box::new(&self.source),
            "tempo" => Box::new(&self.tempo),
            "vis" => Box::new(self.vis),
            "ui" => Box::new(&self.ui),
            _ => return None,
        };
        Some(node)
    }
}

#[cfg(test)]
#[path = "tests/root.rs"]
mod tests;
