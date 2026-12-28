use kithara::{
    effects::{Ceiling, glue_compressor::Amount, saturator::Drive, sub_mono::Frequency},
    host::{
        FxParamChange, FxParamDescriptor, FxParamMapping, FxRackSnapshot, FxSlotAddress,
        FxSlotChange, FxSlotEdit, FxSlotParamSnapshot, FxSlotSnapshot, MasterFx,
    },
    play::CrossfadeLength,
    ui::render::{Node, ReadValue, Scope, StereoLevels, WriteValue},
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

/// The master chain MASTER draws: its assignable slots and the limiter that
/// ends it.
pub(super) struct MasterNode<'a> {
    limiter: LimiterNode,
    slots: SlotsNode<'a>,
}

impl<'a> MasterNode<'a> {
    pub(super) fn new(snapshot: &'a EngineSnapshot) -> Self {
        Self {
            limiter: LimiterNode::new(snapshot),
            slots: SlotsNode::new(&snapshot.fx),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a MasterNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        match segment {
            "limiter" => Some(Box::new(&self.limiter)),
            "slot" => Some(Box::new(&self.slots)),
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
struct LimiterNode {
    enabled: bool,
    reducing: bool,
    travel: f64,
    caption: String,
    ceiling_title: String,
}

impl LimiterNode {
    fn new(snapshot: &EngineSnapshot) -> Self {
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

impl<'a> Node<'a> for &'a LimiterNode {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "enabled" => ReadValue::Bool(self.enabled),
            "reducing" => ReadValue::Bool(self.reducing),
            "ceiling" => ReadValue::Scalar(self.travel),
            "caption" => ReadValue::Text(&self.caption),
            "ceiling_title" => ReadValue::Text(&self.ceiling_title),
            "caption_title" if self.reducing => ReadValue::Text("Gain reduction now"),
            "caption_title" => ReadValue::Text("Ceiling"),
            "protection" => ReadValue::Text(if self.enabled { "ON" } else { "OFF" }),
            "protection_title" if self.enabled => ReadValue::Text("The output is protected"),
            "protection_title" => ReadValue::Text("The output is not protected"),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

/// How MASTER words a processor.
struct Face {
    name: &'static str,
    work: &'static str,
    /// The native value its knobs start at and return to on a reset.
    start: f64,
}

impl Face {
    fn new(choice: MasterFx) -> Option<Self> {
        let (name, work, start) = match choice {
            MasterFx::Sub => ("SUB", "low cut and mono bass", Frequency::DEFAULT.into()),
            MasterFx::Tone => ("EQ", "three-band tone", 1.0),
            MasterFx::Glue => ("GLUE", "bus compressor", Amount::DEFAULT.into()),
            MasterFx::Drive => ("DRIVE", "saturator", Drive::DEFAULT.into()),
            _ => return None,
        };
        Some(Self { name, work, start })
    }

    /// The word documents name `choice` by, in any case.
    fn named(choice: Option<MasterFx>) -> Option<&'static str> {
        choice.map_or(Some("EMPTY"), |fx| Self::new(fx).map(|face| face.name))
    }
}

/// One assignable master slot. Documents number the slots from 1.
#[derive(Clone, Copy)]
pub(in crate::gui) struct MasterSlot<'a> {
    index: usize,
    shown: &'a FxSlotSnapshot,
}

impl<'a> MasterSlot<'a> {
    pub(in crate::gui) fn new(rack: &'a FxRackSnapshot, scope: Scope<'_>) -> Option<Self> {
        let index = scope.get("slot")?.parse::<usize>().ok()?.checked_sub(1)?;
        let shown = rack.slot(FxSlotAddress::Master(index))?;
        shown.choices().next()?;
        Some(Self { index, shown })
    }

    /// The choice `scope` names: an offered processor, or `None` for EMPTY.
    fn choice(self, scope: Scope<'_>) -> Option<Option<MasterFx>> {
        let named = scope.get("choice")?;
        let mut choices = self.shown.choices().map(Some).chain([None]);
        choices.find(|choice| Face::named(*choice).is_some_and(|it| it.eq_ignore_ascii_case(named)))
    }

    /// The native control `scope` names, while its processor stands here.
    fn control(self, scope: Scope<'_>) -> Option<(MasterFx, usize, &'a FxSlotParamSnapshot)> {
        let index = scope.get("param")?.parse().ok()?;
        let choice = self.shown.choice().filter(|_| self.stands(scope))?;
        let mut params = self.shown.params();
        let control = params.nth(index)?;
        params.next()?;
        Some((choice, index, control))
    }

    /// The edit a write to one of the slot's endpoints asks for.
    pub(in crate::gui) fn edit(
        self,
        endpoint: &str,
        scope: Scope<'_>,
        value: &WriteValue,
    ) -> Option<FxSlotChange> {
        let edit = match (endpoint, value) {
            ("select", WriteValue::Trigger) => FxSlotEdit::Select(self.choice(scope)?),
            ("toggle", WriteValue::Trigger) if self.shown.choice().is_some() => {
                FxSlotEdit::Switch(!self.is_on())
            }
            ("control", WriteValue::Scalar(travel)) if travel.is_finite() => {
                let (choice, index, shown) = self.control(scope)?;
                let value = native(shown.descriptor(), *travel);
                FxSlotEdit::Control(choice, FxParamChange { index, value })
            }
            ("control_reset", WriteValue::Trigger) => {
                let (choice, index, _) = self.control(scope)?;
                let value = Face::new(choice)?.start;
                FxSlotEdit::Control(choice, FxParamChange { index, value })
            }
            _ => return None,
        };
        Some(FxSlotChange {
            edit,
            slot: FxSlotAddress::Master(self.index),
        })
    }

    /// Whether the processor is switched on. The switch follows the native
    /// controls, and EMPTY has none.
    fn is_on(self) -> bool {
        let switch = self.shown.params().last();
        switch.is_some_and(|switch| switch.value() > 0.0)
    }

    /// Whether the choice `scope` names stands here.
    fn stands(self, scope: Scope<'_>) -> bool {
        self.choice(scope) == Some(self.shown.choice())
    }
}

/// Where the pointer of a knob stands for the value of `param`.
fn travel(param: &FxSlotParamSnapshot) -> f64 {
    let (from, to) = param.descriptor().range().clone().into_inner();
    match param.descriptor().mapping() {
        Some(FxParamMapping::Log) => (param.value() / from).ln() / (to / from).ln(),
        _ => (param.value() - from) / (to - from),
    }
}

/// The native value a pointer at `travel` asks for, exact at both ends.
fn native(descriptor: &FxParamDescriptor, travel: f64) -> f64 {
    let (from, to) = descriptor.range().clone().into_inner();
    let travel = travel.clamp(0.0, 1.0);
    let value = match descriptor.mapping() {
        Some(FxParamMapping::Log) => from.powf(1.0 - travel) * to.powf(travel),
        _ => from.mul_add(1.0 - travel, to * travel),
    };
    value.clamp(from, to)
}

/// Every master slot, with its live title formatted once.
struct SlotsNode<'a> {
    rack: &'a FxRackSnapshot,
    titles: Vec<String>,
}

impl<'a> SlotsNode<'a> {
    fn new(rack: &'a FxRackSnapshot) -> Self {
        let title = |(number, slot): (usize, &FxSlotSnapshot)| {
            let work = slot.choice().and_then(Face::new);
            let work = work.map_or("empty", |face| face.work);
            format!("Slot {number} \u{b7} {work} \u{b7} click to choose")
        };
        Self {
            rack,
            titles: (1..).zip(rack.master()).map(title).collect(),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a SlotsNode<'b> {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        /// The pointer of the inert knob in an empty slot.
        const REST: f64 = 0.5;

        let slot = MasterSlot::new(self.rack, scope);
        if segment == "hidden" {
            return Some(Box::new(Value(ReadValue::Bool(slot.is_none()))));
        }
        let slot = slot?;
        let choice = slot.shown.choice();
        let value = match segment {
            "on" => ReadValue::Bool(slot.is_on()),
            "name" if choice.is_none() => ReadValue::Text("\u{2014}"),
            "name" => ReadValue::Text(Face::named(choice)?),
            "title" => ReadValue::Text(self.titles.get(slot.index)?),
            "selected" => ReadValue::Bool(slot.stands(scope)),
            "absent" => ReadValue::Bool(!slot.stands(scope)),
            "control" if choice.is_none() => ReadValue::Scalar(REST),
            "control" => ReadValue::Scalar(travel(slot.control(scope)?.2)),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
