use super::binding::{BindingSide, match_inert, read_kind};
use crate::{
    expand::ControlSite,
    interact::recognizers::Edge,
    module::{BindingRef, ControlNode, VuStereoStyle, WaveStyle},
    registry::ValueKind,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Gesture {
    Press,
    Secondary,
    Double,
    Scalar,
    Step,
    Index,
    Text,
    Record,
    Place,
}

#[derive(Clone, Copy)]
pub(crate) struct WriteSlot<'a> {
    pub(crate) binding: Option<&'a BindingRef>,
    pub(crate) child: Option<&'static str>,
    pub(crate) edge: Option<Edge>,
    pub(crate) gesture: Gesture,
    pub(crate) kind: ValueKind,
    pub(in crate::validate) side: BindingSide,
}

impl<'a> WriteSlot<'a> {
    const fn new(binding: Option<&'a BindingRef>, gesture: Gesture, kind: ValueKind) -> Self {
        Self {
            binding,
            gesture,
            kind,
            child: None,
            edge: None,
            side: BindingSide::Write,
        }
    }

    const fn edge(mut self, edge: Edge) -> Self {
        self.edge = Some(edge);
        self
    }

    const fn model(mut self) -> Self {
        self.side = BindingSide::ModelWrite;
        self
    }

    const fn under(mut self, child: &'static str) -> Self {
        self.child = Some(child);
        self
    }
}

pub(crate) const fn primary(control: &ControlNode) -> Option<(Gesture, ValueKind)> {
    if let ControlNode::Segmented { segments, .. } = control
        && !segments.is_empty()
    {
        return Some((Gesture::Text, ValueKind::Text));
    }
    if matches!(
        control,
        ControlNode::VuStereo {
            style: VuStereoStyle::Recorder,
            ..
        }
    ) {
        return None;
    }
    match_inert!(
        control => None,
        ControlNode::Bpm { .. }
        | ControlNode::DeckSummary { .. }
        | ControlNode::Text { .. }
        | ControlNode::Readout { .. }
        | ControlNode::Optional { .. }
        | ControlNode::Popover { .. }
        | ControlNode::Adaptive { .. }
        | ControlNode::Time { .. }
        | ControlNode::Scalar { .. }
        | ControlNode::Meter { .. }
        | ControlNode::Sprite { .. }
        | ControlNode::Lottie { .. }
        | ControlNode::Object { .. }
        | ControlNode::PortalMap { .. }
        | ControlNode::Slot { .. } => None,
        ControlNode::Pressable { .. }
        | ControlNode::Modal { .. }
        | ControlNode::Button { .. }
        | ControlNode::NavItem { .. }
        | ControlNode::TabLarge { .. }
        | ControlNode::Toggle { .. }
        | ControlNode::Checkbox { .. }
        | ControlNode::Chip { .. }
        | ControlNode::SettingsButton { .. } => Some((Gesture::Press, ValueKind::Trigger)),
        ControlNode::Crossfader { .. }
        | ControlNode::Fader { .. }
        | ControlNode::Knob { .. }
        | ControlNode::BipolarKnob { .. }
        | ControlNode::DualRingKnob { .. }
        | ControlNode::RouteBar { .. }
        | ControlNode::Vis { .. }
        | ControlNode::VuStereo { .. }
        | ControlNode::VuVertical { .. }
        | ControlNode::Wave { .. } => Some((Gesture::Scalar, ValueKind::Scalar)),
        ControlNode::Range { .. } => Some((Gesture::Scalar, ValueKind::Range)),
        ControlNode::Segmented { .. }
        | ControlNode::ContextBar { .. }
        | ControlNode::Table { .. }
        | ControlNode::Tree { .. }
        | ControlNode::Select { .. } => Some((Gesture::Index, ValueKind::Index)),
        ControlNode::Search { .. } | ControlNode::PresetSelector { .. } =>
            Some((Gesture::Text, ValueKind::Text)),
        ControlNode::Row { .. } | ControlNode::Column { .. } =>
            Some((Gesture::Step, ValueKind::Scalar)),
        ControlNode::Placed { .. } => Some((Gesture::Place, ValueKind::Point)),
    )
}

pub(super) fn read_slots(
    site: ControlSite<'_>,
) -> impl Iterator<Item = (&BindingRef, Option<ValueKind>)> + '_ {
    let named = [
        (site.status, Some(ValueKind::Text)),
        (site.query, Some(ValueKind::Text)),
        (site.color_read, Some(ValueKind::Color)),
        (site.scope, Some(ValueKind::Scalar)),
        (site.mode, Some(ValueKind::Scalar)),
        (site.zoom, Some(ValueKind::Scalar)),
        (site.master, Some(ValueKind::Bool)),
        (site.active, Some(ValueKind::Bool)),
        (site.disabled, Some(ValueKind::Bool)),
        (site.hint, Some(ValueKind::Text)),
        (site.read, read_kind(site.control)),
    ]
    .into_iter()
    .filter_map(|(binding, kind)| binding.map(|binding| (binding, kind)));
    let sides = site.sides.into_iter().flatten().flat_map(|side| {
        [side.master.as_ref(), side.active.as_ref()]
            .into_iter()
            .flatten()
            .map(|binding| (binding, Some(ValueKind::Bool)))
    });
    named.chain(sides)
}

pub(crate) fn write_slots(site: ControlSite<'_>) -> Vec<WriteSlot<'_>> {
    let mut slots: Vec<WriteSlot<'_>> = Vec::new();
    if let Some((gesture, kind)) = primary(site.control)
        && (site.write.is_some() || matches!(site.control, ControlNode::Range { .. }))
    {
        let slot = WriteSlot::new(site.write, gesture, kind);
        match site.control {
            ControlNode::Range { .. } => {
                slots.push(slot.under("min").edge(Edge::Min));
                slots.push(slot.under("max").edge(Edge::Max));
            }
            ControlNode::ContextBar { .. } | ControlNode::Search { .. } => slots.push(slot.model()),
            ControlNode::Row { entry: Some(_), .. }
            | ControlNode::Column { entry: Some(_), .. } => {
                slots.push(slot);
                slots.push(WriteSlot::new(site.write, Gesture::Scalar, kind));
            }
            _ => slots.push(slot),
        }
    }
    let writes = site.writes;
    let hero = matches!(
        site.control,
        ControlNode::Wave {
            style: WaveStyle::Hero,
            ..
        }
    );
    for (binding, gesture, kind, child, side) in [
        (
            writes.secondary,
            Gesture::Secondary,
            ValueKind::Trigger,
            None,
            BindingSide::Write,
        ),
        (
            writes.double,
            Gesture::Double,
            ValueKind::Trigger,
            None,
            BindingSide::Write,
        ),
        (
            writes.mode,
            Gesture::Index,
            ValueKind::Index,
            None,
            BindingSide::Write,
        ),
        (
            writes.press,
            Gesture::Press,
            ValueKind::Trigger,
            None,
            BindingSide::Write,
        ),
        (
            writes.reset,
            Gesture::Press,
            ValueKind::Trigger,
            None,
            BindingSide::Write,
        ),
        (
            writes.loop_start,
            Gesture::Scalar,
            ValueKind::Scalar,
            Some("loop_start"),
            BindingSide::Write,
        ),
        (
            writes.loop_end,
            Gesture::Scalar,
            ValueKind::Scalar,
            Some("loop_end"),
            BindingSide::Write,
        ),
        (
            writes.zoom,
            Gesture::Scalar,
            ValueKind::Scalar,
            Some("zoom"),
            BindingSide::ModelWrite,
        ),
        (
            writes.query,
            Gesture::Text,
            ValueKind::Text,
            Some("search"),
            BindingSide::ModelWrite,
        ),
        (
            writes.toggle,
            Gesture::Index,
            ValueKind::Index,
            Some("toggle"),
            BindingSide::Write,
        ),
    ] {
        if binding.is_some() || (hero && gesture == Gesture::Scalar && child.is_some()) {
            slots.push(WriteSlot {
                binding,
                child,
                gesture,
                kind,
                side,
                edge: None,
            });
        }
    }
    slots
}

pub(crate) fn column_writes(
    site: ControlSite<'_>,
) -> impl Iterator<Item = (String, BindingRef, Gesture, ValueKind)> + '_ {
    site.columns.iter().flat_map(move |column| {
        let action = column.write().map(|binding| {
            (
                column.action_slot(),
                binding.clone(),
                Gesture::Text,
                ValueKind::Text,
            )
        });
        let width = site.writes.width.map(|binding| {
            let mut scoped = binding.clone();
            if let BindingRef::Command { with, .. }
            | BindingRef::Parameter { with, .. }
            | BindingRef::Model { with, .. }
            | BindingRef::Telemetry { with, .. } = &mut scoped
            {
                with.insert("column".to_owned(), column.id().to_owned());
            }
            (
                format!("width/{}", column.id()),
                scoped,
                Gesture::Scalar,
                ValueKind::Scalar,
            )
        });
        [action, width].into_iter().flatten()
    })
}
