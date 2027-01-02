use kithara::{
    analysis::{Mode, MusicalKey},
    effects::GainDb,
    ui::{
        builtin::{MAJOR_KEY_COLORS, MINOR_KEY_COLORS},
        render::{Node, ReadValue, Scope, WaveBands, WaveformView},
        skin::ColorRole,
        text::TextDoc,
    },
};
use num_traits::cast::AsPrimitive;

use super::value::{Value, impl_child_node};
use crate::{
    deck::{EqMode, TempoPercent},
    engine::DeckSnapshot,
    gui::{deck::consts::TEMPO_RANGE, ui::cache::DeckCache},
    signal::{StageStatus, VerdictKind},
    state::AbrVariant,
};

#[derive(Clone, Copy)]
pub(super) struct DecksNode<'a> {
    decks: &'a [DeckNode<'a>],
}

impl<'a> DecksNode<'a> {
    pub(super) const fn new(decks: &'a [DeckNode<'a>]) -> Self {
        Self { decks }
    }

    fn deck(self, scope: Scope<'_>) -> Option<DeckNode<'a>> {
        let letter = scope.get("deck")?;

        self.decks
            .iter()
            .find(|deck| deck.shown.letter == letter)
            .copied()
    }
}

impl<'a> Node<'a> for DecksNode<'a> {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        self.deck(scope)?.child(segment, scope)
    }
}

#[derive(Clone, Copy)]
pub(super) struct DeckNode<'a> {
    cache: &'a DeckCache,
    shown: &'a DeckSnapshot,
    eq_mode: EqMode,
    text: Option<&'a TextDoc>,
    focused: bool,
}

impl<'a> DeckNode<'a> {
    pub(super) const fn new(
        shown: &'a DeckSnapshot,
        cache: &'a DeckCache,
        eq_mode: EqMode,
        focused: bool,
    ) -> Self {
        Self {
            cache,
            shown,
            eq_mode,
            text: None,
            focused,
        }
    }

    pub(super) const fn with_text(mut self, text: &'a TextDoc) -> Self {
        self.text = Some(text);
        self
    }
}

impl_child_node!(DeckNode<'a>, |this, segment, _scope| {
    let node: Box<dyn Node<'a> + 'a> = match segment {
        "playback" => Box::new(PlaybackNode {
            shown: this.shown,
            cache: this.cache,
            eq_mode: this.eq_mode,
        }),
        "track" => Box::new(TrackNode {
            shown: this.shown,
            cache: this.cache,
        }),
        "tempo" => Box::new(TempoNode {
            tempo: this.shown.tempo,
        }),
        "eq" => Box::new(EqNode {
            shown: this.shown,
            mode: this.eq_mode,
        }),
        "key" => Box::new(KeyNode {
            shown: this.shown,
            cache: this.cache,
        }),
        "stream" => Box::new(StreamNode {
            shown: this.shown,
            cache: this.cache,
        }),
        "signal_path" => Box::new(SignalPathNode {
            shown: this.shown,
            text: this.text,
        }),
        "view" => Box::new(ViewNode { cache: this.cache }),
        "focused" => Box::new(Value(ReadValue::Bool(this.focused))),
        _ => return None,
    };
    Some(node)
});

#[derive(Clone, Copy)]
struct PlaybackNode<'a> {
    cache: &'a DeckCache,
    shown: &'a DeckSnapshot,
    eq_mode: EqMode,
}

impl PlaybackNode<'_> {
    fn actual_position(self) -> f64 {
        if self.shown.published.is_some() {
            self.shown.actual_position().unwrap_or(0.0)
        } else {
            self.shown.position.max(0.0)
        }
    }

    fn duration(self) -> f64 {
        if self.shown.published.is_some() {
            self.shown.published_duration().unwrap_or(0.0)
        } else {
            self.shown.duration.max(0.0)
        }
    }

    fn normalized(self) -> f64 {
        let duration = self.duration();
        if duration > 0.0 {
            (self.actual_position() / duration).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

impl_child_node!(PlaybackNode<'a>, |this, segment, _scope| {
    let value = match segment {
        "waveform" => ReadValue::Waveform(WaveformView {
            buckets: &this.cache.wave,
            bands: match this.eq_mode {
                EqMode::ThreeBand => WaveBands::Three,
                EqMode::FourBand => WaveBands::Four,
            },
            revision: this.cache.wave_revision,
            beats: &this.shown.analysis.beats,
            downbeats: &this.shown.analysis.downbeats,
            unready: &this.shown.analysis.unready,
            bpm: this.shown.analysis.bpm,
            r#loop: None,
            cues: &[],
        }),
        "playing" => ReadValue::Bool(this.shown.playing),
        "synced" => ReadValue::Bool(this.shown.sync_actual()),
        "sync_requested" => ReadValue::Bool(this.shown.sync_requested()),
        "sync_status" => ReadValue::Text(&this.cache.sync_status),
        "actual_available" => ReadValue::Bool(this.shown.consumed().is_some()),
        "seek_pending" => ReadValue::Bool(this.shown.requested_position().is_some()),
        "transition_superseded" => ReadValue::Bool(this.shown.superseded_transition().is_some()),
        "requested_position_secs" => {
            ReadValue::Scalar(this.shown.requested_position()?.as_secs_f64().max(0.0))
        }
        "position_secs" => ReadValue::Scalar(this.actual_position()),
        "duration_secs" => ReadValue::Scalar(this.duration()),
        "position_normalized" => ReadValue::Scalar(this.normalized()),
        "tempo" => ReadValue::Text(&this.cache.tempo),
        "bpm" => ReadValue::Text(&this.cache.bpm),
        "remain" => ReadValue::Text(&this.cache.remain),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct TrackNode<'a> {
    cache: &'a DeckCache,
    shown: &'a DeckSnapshot,
}

fn key_color(key: MusicalKey) -> ColorRole {
    let roles = match key.mode {
        Mode::Major => &MAJOR_KEY_COLORS,
        Mode::Minor => &MINOR_KEY_COLORS,
    };
    roles[key.open_key_index()]
}

impl<'a> Node<'a> for TrackNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "title" => ReadValue::Text(title(self.shown)?),
            "source_kind" => ReadValue::Text(&self.cache.subtitle),
            "key" => ReadValue::Text(self.shown.analysis.key.map_or("", MusicalKey::open_key)),
            "key_color" => ReadValue::Color(key_color(self.shown.analysis.key?)),
            "artwork" => ReadValue::Image(self.cache.artwork.image()?),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
struct TempoNode {
    tempo: TempoPercent,
}

impl<'a> Node<'a> for TempoNode {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let range = f64::from(TEMPO_RANGE);
        let value = match segment {
            "rate" => ReadValue::Scalar((f64::from(f32::from(self.tempo)) + range) / (range * 2.0)),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
struct KeyNode<'a> {
    cache: &'a DeckCache,
    shown: &'a DeckSnapshot,
}

impl KeyNode<'_> {
    fn sounding(&self) -> Option<MusicalKey> {
        self.shown.analysis.key.map(|key| {
            let speed = f64::from(self.shown.speed);
            let factor = if self.shown.warp_controls_available {
                self.shown.settings.controls().pitch().factor(speed)
            } else {
                speed
            };
            let shift = (12.0 * factor.log2()).round().rem_euclid(12.0).as_();
            key.transposed(shift)
        })
    }
}

impl<'a> Node<'a> for KeyNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "locked" => ReadValue::Bool(
                self.shown.warp_controls_available
                    && self.shown.settings.controls().pitch().keylock(),
            ),
            "lock_hidden" => ReadValue::Bool(!self.shown.warp_controls_available),
            "sounding" => ReadValue::Text(self.sounding().map_or("", MusicalKey::open_key)),
            "color" => ReadValue::Color(key_color(self.sounding()?)),
            "sounding_hidden" => ReadValue::Bool(self.shown.analysis.key.is_none()),
            "transpose_hidden" => ReadValue::Bool(self.cache.transpose.is_empty()),
            "transpose" => ReadValue::Text(&self.cache.transpose),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
struct StreamNode<'a> {
    cache: &'a DeckCache,
    shown: &'a DeckSnapshot,
}

impl<'a> StreamNode<'a> {
    const AUTO_SLOT: &'static str = "auto";

    fn active(self, slot: &str) -> bool {
        if slot == Self::AUTO_SLOT {
            return self.shown.stream.is_auto;
        }
        let picked = self.shown.stream.selected;
        !self.shown.stream.is_auto
            && self
                .rung(slot)
                .is_some_and(|rung| picked == Some(rung.index))
    }

    fn rung(self, slot: &str) -> Option<&'a AbrVariant> {
        self.shown.stream.variants.get(slot.parse::<usize>().ok()?)
    }
}

impl_child_node!(StreamNode<'a>, |this, segment, scope| {
    let stream = *this;
    let value = match segment {
        "quality" => ReadValue::Text(&stream.cache.quality),
        "quality_hidden" => ReadValue::Bool(
            stream.shown.stream.variants.is_empty() && !stream.shown.stream.awaiting_ladder,
        ),
        "quality_ready" => ReadValue::Bool(!stream.shown.stream.awaiting_ladder),
        "error_hidden" => ReadValue::Bool(!stream.shown.stream.failed),
        "auto_hidden" => ReadValue::Bool(!stream.shown.stream.auto_available),
        "variant_active" => ReadValue::Bool(stream.active(scope.get("variant")?)),
        "variant_hidden" => {
            let variant = scope.get("variant")?;
            ReadValue::Bool(stream.rung(variant).is_none())
        }
        "variant_label" => ReadValue::Text(&stream.rung(scope.get("variant")?)?.label),
        "variant_sub" => ReadValue::Text(&stream.rung(scope.get("variant")?)?.detail),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct SignalPathNode<'deck> {
    shown: &'deck DeckSnapshot,
    text: Option<&'deck TextDoc>,
}

impl_child_node!(SignalPathNode<'a>, |this, segment, scope| {
    const STAGES: [(&str, &str); 7] = [
        ("deck.signal_path.stage.transport", "Transport & Codec"),
        ("deck.signal_path.stage.loudness", "Loudness Trim"),
        ("deck.signal_path.stage.stretch", "Time-Stretch"),
        ("deck.signal_path.stage.eq_fx", "EQ & FX"),
        ("deck.signal_path.stage.dynamics", "Limiter & Crossfade"),
        ("deck.signal_path.stage.resampling", "Resampling"),
        ("deck.signal_path.stage.output", "Output Device"),
    ];
    let view = &this.shown.signal_path_view;
    let idx = || scope.get("stage")?.parse::<usize>().ok();
    let row = || view.stages.get(idx()?);
    let tr = |k: &str, default_text: &'a str| {
        this.text
            .and_then(|t| (!k.is_empty()).then(|| t.get(k))?)
            .unwrap_or(default_text)
    };
    let value = match segment {
        "hidden" => ReadValue::Bool(this.shown.signal_path.is_none()),
        "clean" => ReadValue::Bool(view.verdict.is_clean()),
        "unverified" => ReadValue::Bool(view.verdict == VerdictKind::Unverified),
        "verdict" => ReadValue::Text(tr(view.verdict.text_key(), view.verdict.label())),
        "summary" => ReadValue::Text(&view.summary),
        "stage_count" => ReadValue::Scalar(view.stages.len().as_()),
        "stage_hidden" => ReadValue::Bool(row().is_none()),
        "stage_active" => ReadValue::Bool(row().is_some_and(|r| r.status == StageStatus::Active)),
        "stage_bypassed" => {
            ReadValue::Bool(row().is_some_and(|r| r.status == StageStatus::Bypassed))
        }
        "stage_label" => {
            let (_r, i) = (row()?, idx()?);
            let (key, default_text) = STAGES.get(i)?;
            ReadValue::Text(tr(key, default_text))
        }
        "stage_detail" => ReadValue::Text(&row()?.detail),
        "stage_status" => {
            let s = row()?.status;
            ReadValue::Text(tr(s.text_key(), s.label()))
        }
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct EqNode<'a> {
    shown: &'a DeckSnapshot,
    mode: EqMode,
}

impl<'a> Node<'a> for EqNode<'a> {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "bands" => ReadValue::Scalar(self.mode.bands().len().as_()),
            "selected" => ReadValue::Bool(self.drawn(scope.get("bands")?)),
            band => eq_value(self.shown.eq_bands.get(self.mode.band(band)?))?,
        };
        Some(Box::new(Value(value)))
    }
}

impl EqNode<'_> {
    fn drawn(&self, bands: &str) -> bool {
        bands.parse::<usize>() == Ok(self.mode.bands().len())
    }
}

#[derive(Clone, Copy)]
struct ViewNode<'a> {
    cache: &'a DeckCache,
}

impl<'a> Node<'a> for ViewNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "zoom" => ReadValue::Scalar(self.cache.view.zoom?),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
pub(super) struct EngineNode {
    load: f32,
}

impl EngineNode {
    pub(super) fn new(decks: &[DeckNode<'_>]) -> Self {
        let load = decks
            .iter()
            .map(|deck| deck.shown.engine_load.load())
            .fold(0.0, f32::max);
        Self { load }
    }
}

impl<'a> Node<'a> for EngineNode {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "load" => ReadValue::Scalar(self.load.as_()),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

fn title(ui: &DeckSnapshot) -> Option<&str> {
    (!ui.track_name.trim().is_empty()).then_some(&ui.track_name)
}

fn eq_value(db: Option<&GainDb>) -> Option<ReadValue<'static>> {
    Some(ReadValue::Scalar(f64::from(db?.knob())))
}
