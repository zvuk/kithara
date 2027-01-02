use kithara::{
    effects::GainDb,
    events::TrackId,
    play::{PitchStep, Position},
    signal::SegmentId,
};

use crate::{
    deck::{EqMode, TempoPercent},
    engine::{DeckCmd, DeckSnapshot},
};

pub(crate) mod consts {
    use super::TempoPercent;

    /// Tempo travel either way, in percent: tempo spans `-TEMPO_RANGE` to
    /// `+TEMPO_RANGE`.
    pub(crate) const TEMPO_RANGE: f32 = TempoPercent::MAX.0;

    /// What one wheel detent over the TEMPO block is worth, in percent.
    pub(crate) const TEMPO_STEP: f32 = 1.5;
}

/// Everything a single deck can be told to do. Carries no deck identity: the
/// composer that renders a deck maps this into `Message::Deck(id, msg)`.
#[derive(Debug, Clone)]
pub(crate) enum DeckMsg {
    TogglePlayPause,
    Next,
    Prev,
    SeekTrack {
        item: TrackId,
        signal_origin: u64,
        segment: SegmentId,
        to: Position,
    },
    EqBandChanged(usize, GainDb),
    DeleteTrack,
    SetTempo(TempoPercent),
    SetQuality(Option<usize>),
    ToggleSync,
    Pitch(PitchStep),
}

pub(crate) fn command(shown: &DeckSnapshot, eq_mode: EqMode, msg: &DeckMsg) -> Option<DeckCmd> {
    Some(match *msg {
        DeckMsg::TogglePlayPause => DeckCmd::TogglePlay,
        DeckMsg::Next => DeckCmd::Next,
        DeckMsg::Prev => DeckCmd::Prev,
        DeckMsg::SeekTrack {
            item,
            signal_origin,
            segment,
            to,
        } => DeckCmd::SeekTrack {
            item,
            signal_origin,
            segment,
            to,
        },
        DeckMsg::EqBandChanged(band, gain) => DeckCmd::SetEqGain {
            band,
            gain,
            layout: eq_mode,
        },
        DeckMsg::DeleteTrack => {
            let current = shown.current_track_index?;
            DeckCmd::RemoveTrack(shown.tracks.get(current)?.id)
        }
        DeckMsg::SetTempo(tempo) => DeckCmd::SetTempo(tempo),
        DeckMsg::SetQuality(variant) => DeckCmd::SetQuality {
            track: shown.tracks.get(shown.current_track_index?)?.id,
            variant,
            resolved: None,
        },
        DeckMsg::ToggleSync => DeckCmd::ToggleSync,
        DeckMsg::Pitch(step) => DeckCmd::Pitch(step),
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::consts::{TEMPO_RANGE, TEMPO_STEP};

    #[kithara::test]
    fn the_whole_travel_is_within_reach_of_a_few_detents() {
        const REACH: f32 = 40.0;

        let detents = TEMPO_RANGE / TEMPO_STEP;
        assert!(
            detents <= REACH,
            "one end of the travel takes {detents} detents"
        );
    }
}
