use kithara::{
    effects::Ceiling,
    play::CrossfadeLength,
    ui::render::{Node, ReadValue, Scope, StereoLevels},
};
use num_traits::cast::AsPrimitive;

use super::value::{Value, impl_child_node};
use crate::{
    engine::{DeckSnapshot, EngineSnapshot},
    mix::MixState,
};

#[derive(Clone, Copy)]
pub(super) struct MixNode<'a> {
    mix: &'a MixState,
    length_label: &'a str,
}

impl<'a> MixNode<'a> {
    pub(super) const fn new(mix: &'a MixState, length_label: &'a str) -> Self {
        Self { mix, length_label }
    }
}

impl<'a> Node<'a> for MixNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "crossfade_duration_text" => ReadValue::Text(self.length_label),
            "crossfader" => ReadValue::Scalar(f64::from(self.mix.position)),
            "crossfade_duration_unit_index" => ReadValue::Scalar(match self.mix.crossfade_length {
                CrossfadeLength::Bars(_) => 0.0,
                CrossfadeLength::Seconds(_) => 1.0,
            }),
            "crossfade_duration_value" => ReadValue::Scalar(match self.mix.crossfade_length {
                CrossfadeLength::Seconds(s) => f64::from(s),
                CrossfadeLength::Bars(b) => f64::from(b.get()),
            }),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

/// The master bus. Its level is the loudest of `MixState::levels` over the
/// published strips, times `volume`; an invalid mix answers nothing.
#[derive(Clone, Copy)]
pub(super) struct OutputNode<'a> {
    mix: &'a MixState,
    decks: &'a [DeckSnapshot],
    volume: f32,
}

impl<'a> OutputNode<'a> {
    pub(super) const fn new(mix: &'a MixState, decks: &'a [DeckSnapshot], volume: f32) -> Self {
        Self { mix, decks, volume }
    }

    fn passing(self) -> Option<f32> {
        let strips = self.decks.iter().map(|deck| &deck.strip);

        let loudest = self
            .mix
            .levels(strips)
            .ok()?
            .into_iter()
            .fold(0.0, f32::max);
        Some(loudest * self.volume)
    }
}

impl_child_node!(OutputNode<'a>, |this, segment, _scope| {
    let value = match segment {
        "levels" => {
            let passing = this.passing()?;
            ReadValue::Stereo(StereoLevels {
                l: passing,
                r: passing,
                volume: this.volume,
            })
        }
        "volume" => ReadValue::Scalar(f64::from(this.volume)),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
pub(super) struct PlayerNode<'a> {
    output: OutputNode<'a>,
}

impl<'a> PlayerNode<'a> {
    pub(super) const fn new(mix: &'a MixState, decks: &'a [DeckSnapshot], volume: f32) -> Self {
        Self {
            output: OutputNode::new(mix, decks, volume),
        }
    }
}

impl<'a> Node<'a> for PlayerNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        match segment {
            "output" => Some(Box::new(self.output)),
            _ => None,
        }
    }
}

/// The travel of the limiter's ceiling dial, from -12 dB to full scale.
pub(in crate::gui) struct CeilingDial;

impl CeilingDial {
    /// The travel of a reset, at -0.3 dB.
    pub(in crate::gui) const RESET: f64 = 0.975;
    const TRAVEL_DB: f64 = 12.0;

    /// Decibels from `ceiling` up to full scale.
    fn below(ceiling: Ceiling) -> f64 {
        20.0 * f64::from(f32::from(ceiling)).recip().log10()
    }

    /// The ceiling a pointer at `travel` asks for.
    pub(in crate::gui) fn ceiling(travel: f64) -> Option<Ceiling> {
        let below = (1.0 - travel.clamp(0.0, 1.0)) * Self::TRAVEL_DB;
        Ceiling::try_from(AsPrimitive::<f32>::as_(10_f64.powf(-below / 20.0))).ok()
    }
}

/// The limiter at the end of the master chain, with its live words formatted
/// once.
pub(super) struct MasterNode {
    enabled: bool,
    reducing: bool,
    travel: f64,
    caption: String,
    ceiling_title: String,
}

impl MasterNode {
    pub(super) fn new(snapshot: &EngineSnapshot) -> Self {
        let settings = &snapshot.host_settings;
        let enabled = settings.limiter_enabled();
        let reducing = enabled && snapshot.limiter_reduction > 0.0;
        let below = CeilingDial::below(settings.limiter_ceiling());
        let ceiling = lowered((below * 10.0).round() / 10.0);
        let reset = lowered((1.0 - CeilingDial::RESET) * CeilingDial::TRAVEL_DB);

        Self {
            enabled,
            reducing,
            travel: (1.0 - below / CeilingDial::TRAVEL_DB).clamp(0.0, 1.0),
            ceiling_title: format!("Ceiling {ceiling} \u{b7} double-click \u{2014} {reset}"),
            caption: if reducing {
                lowered(snapshot.limiter_reduction.into())
            } else {
                ceiling
            },
        }
    }
}

/// `below` full scale, in decibels.
fn lowered(below: f64) -> String {
    let sign = if below > 0.0 { "\u{2212}" } else { "" };
    format!("{sign}{below:.1} dB")
}

impl<'a> Node<'a> for &'a MasterNode {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        match segment {
            "limiter" => Some(Box::new(LimiterNode(self))),
            _ => None,
        }
    }
}

struct LimiterNode<'a>(&'a MasterNode);

impl<'a> Node<'a> for LimiterNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let limiter = self.0;
        let value = match segment {
            "enabled" => ReadValue::Bool(limiter.enabled),
            "reducing" => ReadValue::Bool(limiter.reducing),
            "ceiling" => ReadValue::Scalar(limiter.travel),
            "caption" => ReadValue::Text(&limiter.caption),
            "ceiling_title" => ReadValue::Text(&limiter.ceiling_title),
            "caption_title" if limiter.reducing => ReadValue::Text("Gain reduction now"),
            "caption_title" => ReadValue::Text("Ceiling"),
            "protection" => ReadValue::Text(if limiter.enabled { "ON" } else { "OFF" }),
            "protection_title" if limiter.enabled => ReadValue::Text("The output is protected"),
            "protection_title" => ReadValue::Text("The output is not protected"),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
pub(super) struct StripsNode<'a> {
    snapshot: &'a EngineSnapshot,
}

impl<'a> StripsNode<'a> {
    pub(super) const fn new(snapshot: &'a EngineSnapshot) -> Self {
        Self { snapshot }
    }
}

impl_child_node!(StripsNode<'a>, |this, segment, scope| {
    let strip = &this.snapshot.lettered(scope.get("deck")?)?.strip;

    let value = match segment {
        "muted" => ReadValue::Bool(strip.muted),
        "gain" => ReadValue::Scalar(strip.gain_knob()),
        "fader" => ReadValue::Scalar(f64::from(strip.fader)),
        "volume" => ReadValue::Stereo(StereoLevels {
            volume: strip.fader,
            ..StereoLevels::default()
        }),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});
