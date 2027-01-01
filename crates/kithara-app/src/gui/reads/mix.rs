use kithara::{
    effects::{Ceiling, glue_compressor::Amount, saturator::Drive, sub_mono::Frequency},
    host::{
        FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxRackSnapshot,
        FxSlotAddress, FxSlotChange, FxSlotEdit, FxSlotParamSnapshot, FxSlotSnapshot, MasterFx,
    },
    play::CrossfadeLength,
    ui::{
        render::{Node, ReadValue, Scope, Skin, StereoLevels, WriteValue},
        skin::BipolarKnobSkin,
    },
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
    skin: &'a Skin,
    snapshot: &'a EngineSnapshot,
}

impl<'a> StripsNode<'a> {
    pub(super) const fn new(snapshot: &'a EngineSnapshot, skin: &'a Skin) -> Self {
        Self { skin, snapshot }
    }
}

impl_child_node!(StripsNode<'a>, |this, segment, scope| {
    let deck = this.snapshot.lettered(scope.get("deck")?)?;
    let strip = &deck.strip;

    let value = match segment {
        "filter" => ReadValue::Scalar(deck.filter.into()),
        "active" => ReadValue::Bool(
            deck.routes
                .iter()
                .flatten()
                .any(|amount| f32::from(*amount) != 0.0),
        ),
        "unavailable" => ReadValue::Bool(deck.routes[rack_slot(scope)?].is_none()),
        "route" => {
            let unit = rack_slot(scope)?;
            let amount = f32::from(deck.routes[unit]?);
            let position = if amount == 0.0 {
                deck.zero_positions[unit]
            } else {
                route_dial(this.skin, deck.letter, unit).position(amount)
            };
            ReadValue::Scalar(position.into())
        }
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

pub(super) struct MasterNode<'snapshot> {
    limiter: LimiterNode,
    slots: SlotsNode<'snapshot>,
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
    const DB_LOG_BASE: f64 = 10.0;
    const DB_PER_DECADE: f64 = 20.0;
    /// The travel of a reset, at -0.3 dB.
    pub(in crate::gui) const RESET: f64 = 0.975;
    const TRAVEL_DB: f64 = 12.0;

    fn below(ceiling: Ceiling) -> f64 {
        Self::DB_PER_DECADE * f64::from(f32::from(ceiling)).recip().log10()
    }

    pub(in crate::gui) fn ceiling(travel: f64) -> Option<Ceiling> {
        let below = (1.0 - travel.clamp(0.0, 1.0)) * Self::TRAVEL_DB;
        let gain = Self::DB_LOG_BASE.powf(-below / Self::DB_PER_DECADE);
        Ceiling::try_from(AsPrimitive::<f32>::as_(gain)).ok()
    }
}

struct LimiterNode {
    enabled: bool,
    reducing: bool,
    travel: f64,
    caption: String,
    ceiling_title: String,
}

impl LimiterNode {
    fn new(snapshot: &EngineSnapshot) -> Self {
        const TENTHS: f64 = 10.0;
        let settings = &snapshot.host_settings;
        let enabled = settings.limiter_enabled();
        let reducing = enabled && snapshot.limiter_reduction > 0.0;
        let below = CeilingDial::below(settings.limiter_ceiling());
        let ceiling = lowered((below * TENTHS).round() / TENTHS);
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

    fn named(choice: Option<MasterFx>) -> Option<&'static str> {
        choice.map_or(Some("EMPTY"), |fx| Self::new(fx).map(|face| face.name))
    }
}

/// One assignable master slot. Documents number the slots from 1.
#[derive(Clone, Copy)]
pub(in crate::gui) struct MasterSlot<'rack> {
    index: usize,
    shown: &'rack FxSlotSnapshot,
}

impl<'a> MasterSlot<'a> {
    pub(in crate::gui) fn new(rack: &'a FxRackSnapshot, scope: Scope<'_>) -> Option<Self> {
        let index = scope.get("slot")?.parse::<usize>().ok()?.checked_sub(1)?;
        let shown = rack.slot(FxSlotAddress::Master(index))?;
        shown.choices().next()?;
        Some(Self { index, shown })
    }

    fn choice(self, scope: Scope<'_>) -> Option<Option<MasterFx>> {
        let named = scope.get("choice")?;
        let mut choices = self.shown.choices().map(Some).chain([None]);
        choices.find(|choice| Face::named(*choice).is_some_and(|it| it.eq_ignore_ascii_case(named)))
    }

    fn control(self, scope: Scope<'_>) -> Option<(MasterFx, usize, &'a FxSlotParamSnapshot)> {
        let index = scope.get("param")?.parse().ok()?;
        let choice = self.shown.choice().filter(|_| self.stands(scope))?;
        let mut params = self.shown.params();
        let control = params.nth(index)?;
        params.next()?;
        Some((choice, index, control))
    }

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

    fn stands(self, scope: Scope<'_>) -> bool {
        self.choice(scope) == Some(self.shown.choice())
    }
}

fn travel(param: &FxSlotParamSnapshot) -> f64 {
    let (from, to) = param.descriptor().range().clone().into_inner();
    if param.value() == from {
        return 0.0;
    }
    if param.value() == to {
        return 1.0;
    }
    match param.descriptor().mapping() {
        Some(FxParamMapping::Log) => (param.value() / from).ln() / (to / from).ln(),
        _ => (param.value() - from) / (to - from),
    }
}

fn native(descriptor: &FxParamDescriptor, travel: f64) -> f64 {
    let (from, to) = descriptor.range().clone().into_inner();
    let travel = travel.clamp(0.0, 1.0);
    if travel == 0.0 {
        return from;
    }
    if travel == 1.0 {
        return to;
    }
    let value = match descriptor.mapping() {
        Some(FxParamMapping::Log) => from.powf(1.0 - travel) * to.powf(travel),
        _ => from.mul_add(1.0 - travel, to * travel),
    };
    if descriptor.mapping().is_none() {
        value.round()
    } else {
        value.clamp(from, to)
    }
}

struct SlotsNode<'rack> {
    rack: &'rack FxRackSnapshot,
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

pub(in crate::gui) fn rack_slot(scope: Scope<'_>) -> Option<usize> {
    let slot = scope.get("slot")?.parse().ok()?;
    (slot < 4).then_some(slot)
}

pub(in crate::gui) fn route_dial(skin: &Skin, letter: &str, unit: usize) -> BipolarKnobSkin {
    skin.at(&format!("mixer/fx{unit}/{letter}")).bipolar_knob
}

pub(in crate::gui) fn rack_edit(
    rack: &FxRackSnapshot,
    selected: usize,
    scope: Scope<'_>,
    position: f64,
) -> Option<FxSlotChange> {
    if rack_slot(scope)? != selected || !(0.0..=1.0).contains(&position) {
        return None;
    }
    let slot = FxSlotAddress::Rack(selected);
    let index = scope.get("param")?.parse().ok()?;
    let domain = rack.parameter(slot, index)?.descriptor();
    let value = native(domain, position);
    domain
        .contains(value)
        .then(|| FxSlotChange::new(slot, index, value))
}

pub(super) struct RackNode {
    selected: usize,
    controls: Vec<(f64, String)>,
}

impl RackNode {
    pub(super) fn new(snapshot: &EngineSnapshot, selected: usize) -> Self {
        let controls = snapshot
            .fx
            .slot(FxSlotAddress::Rack(selected))
            .into_iter()
            .flat_map(FxSlotSnapshot::params)
            .map(|param| (travel(param), caption(param, snapshot.output_rate)))
            .collect();
        Self { selected, controls }
    }
}

fn caption(param: &FxSlotParamSnapshot, rate: u32) -> String {
    const MILLI: f64 = 1000.0;
    const PERCENT: f64 = 100.0;
    let value = param.value();
    match param.descriptor().unit() {
        FxParamUnit::Frames if rate > 0 => format!("{:.0}ms", value * MILLI / f64::from(rate)),
        FxParamUnit::Frames => format!("{value:.0}fr"),
        FxParamUnit::Seconds if *param.descriptor().range().end() < 1.0 => {
            format!("{:.1}ms", value * MILLI)
        }
        FxParamUnit::Seconds => format!("{value:.1}s"),
        FxParamUnit::Hertz if value >= MILLI => format!("{:.1}k", value / MILLI),
        FxParamUnit::Hertz if value < 10.0 => format!("{value:.2}Hz"),
        FxParamUnit::Hertz => format!("{value:.0}Hz"),
        FxParamUnit::Ratio => format!("{:.0}%", value * PERCENT),
        FxParamUnit::Decibels => format!("{value:.1}dB"),
    }
}

impl<'a> Node<'a> for &'a RackNode {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let selected = rack_slot(scope) == Some(self.selected);
        let control = || {
            self.controls
                .get(scope.get("param")?.parse::<usize>().ok()?)
                .filter(|_| selected)
        };
        let value = match segment {
            "slot" => ReadValue::Scalar(self.selected.as_()),
            "selected" => ReadValue::Bool(selected),
            "absent" => ReadValue::Bool(control().is_none()),
            "caption" => ReadValue::Text(&control()?.1),
            "control" => ReadValue::Scalar(control()?.0),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::host::{
        DEFAULT_MAX_SAMPLE_RATE, FxParamDescriptor, FxSlotEdit, HostSettings, production_fx_rack,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::pools::AppPools;

    #[kithara::test]
    fn rack_controls_use_native_domains_and_the_current_rate() {
        let rate = HostSettings::default().sample_rate();
        let declared = production_fx_rack::<AppPools>(rate, DEFAULT_MAX_SAMPLE_RATE);
        let rack = FxRackSnapshot::new(declared.iter().map(|slot| slot.parameters()), []);
        for (unit, units) in [
            &["s", "%", "%"][..],
            &["ms", "%", "Hz"],
            &["ms", "Hz", "ms", "%"],
            &["Hz", "%", "k", "%"],
        ]
        .into_iter()
        .enumerate()
        {
            let at = FxSlotAddress::Rack(unit);
            for (index, suffix) in units.iter().enumerate() {
                let key = format!("rack.control@slot={unit},param={index}");
                let scope = Scope::split(&key).1;
                let param = rack.parameter(at, index).unwrap();
                assert!(caption(param, rate.get()).ends_with(suffix), "{key}");
                let (low, high) = param.descriptor().range().clone().into_inner();
                for (dial, value) in [(0.0, low), (1.0, high)] {
                    let change = rack_edit(&rack, unit, scope, dial).unwrap();
                    assert_eq!(change, FxSlotChange::new(at, index, value));
                    let mut shown = rack.clone();
                    for cell in rack.resolve(&[change]).unwrap() {
                        shown.apply(cell, None);
                    }
                    assert_eq!(travel(shown.parameter(at, index).unwrap()), dial);
                }
                let change = rack_edit(&rack, unit, scope, travel(param)).unwrap();
                let FxSlotEdit::Param(edit) = change.edit else {
                    panic!("fixed slot")
                };
                assert!((edit.value - param.value()).abs() < 1e-8, "{key}");
                assert!(rack_edit(&rack, (unit + 1) % 4, scope, 0.5).is_none());
                for bad in [f64::NAN, f64::INFINITY, -0.01, 1.01] {
                    assert!(rack_edit(&rack, unit, scope, bad).is_none());
                }
            }
        }
        let stepped = FxParamDescriptor::checked(1.0..=4.0, FxParamUnit::Frames, None).unwrap();
        assert_eq!(native(&stepped, 0.51), 3.0);
        let mut changed = rack.clone();
        let change = FxSlotChange::new(FxSlotAddress::Rack(1), 0, 12000.0);
        for cell in rack.resolve(&[change]).unwrap() {
            changed.apply(cell, None);
        }
        let time = changed.parameter(FxSlotAddress::Rack(1), 0).unwrap();
        assert_eq!(caption(time, 48000), "250ms");
        assert_eq!(caption(time, 96000), "125ms");
        for key in ["rack.control@slot=4,param=0", "rack.control@slot=1,param=3"] {
            let scope = Scope::split(key).1;
            assert!(
                rack_edit(
                    &rack,
                    scope.get("slot").unwrap().parse().unwrap(),
                    scope,
                    0.5
                )
                .is_none()
            );
        }
    }
}
