//! What the settings window shows, records and puts back in force.

use std::collections::{BTreeMap, BTreeSet};

use kithara::ui::render::{ReadValue, WriteValue};
use num_traits::{ToPrimitive, cast::AsPrimitive};
use serde_yaml_ng::Value;

use super::consts::SECTIONS;
pub(crate) use super::platform::Writer;
use crate::{
    deck::EqMode,
    document::{
        SettingsSource,
        preferences::{ApplyClass, Edit, Key, Leaf, Shape, admits, admitted, edit_path, read_path},
    },
    engine::EngineSnapshot,
    gui::{message::Message, settings::sections::Section},
};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, vis = "pub(in crate::gui)")]
pub(crate) struct Settings {
    base: Value,
    /// Last confirmed edit per key, ordered by sequence.
    confirmed: BTreeMap<&'static str, (u64, Option<Value>)>,
    patch: Value,
    /// Startup values, restored by RESET for live keys.
    startup: BTreeMap<&'static str, Value>,
    texts: BTreeMap<&'static str, String>,
    pending: BTreeSet<&'static str>,
    refusals: BTreeMap<&'static str, String>,
    #[field(get, vis = "pub(in crate::gui)")]
    selected: String,
    /// Newest edit awaiting acknowledgement, per key.
    issued: BTreeMap<&'static str, u64>,
    #[field(with)]
    plugin_head: Option<String>,
    writer: Writer,
}

impl Settings {
    pub(crate) fn new(source: SettingsSource, writer: Writer) -> Self {
        let mut settings = Self {
            base: source.base,
            confirmed: BTreeMap::new(),
            patch: source.patch,
            startup: BTreeMap::new(),
            texts: BTreeMap::new(),
            pending: BTreeSet::new(),
            refusals: BTreeMap::new(),
            selected: String::new(),
            issued: BTreeMap::new(),
            plugin_head: None,
            writer,
        };
        settings.confirmed = admitted_keys()
            .filter_map(|admitted| {
                let value = read_path(&settings.patch, admitted)?.clone();
                Some((admitted, (0, Some(value))))
            })
            .collect();
        settings.startup = admitted_keys()
            .filter_map(|admitted| {
                let value = settings.configured(admitted)?;
                Some((admitted, value))
            })
            .collect();
        settings.refresh();
        settings
    }

    /// Tracks the document-owned selected section for RESET.
    pub(in crate::gui) fn stand(&mut self, section: &str) {
        if self.selected == section {
            return;
        }
        self.selected.clear();
        self.selected.push_str(section);
    }

    /// Successful answers repair the patch unless a newer edit awaits its answer.
    /// Only the newest refusal rolls back to the last confirmed value.
    pub(in crate::gui) fn reconcile(&mut self) {
        for outcome in self.writer.drain() {
            let latest = self.issued.get(outcome.key) == Some(&outcome.issued);
            if latest {
                self.issued.remove(outcome.key);
            }
            match (outcome.edit, outcome.refused) {
                (edit, None) => {
                    let written = match edit {
                        Edit::Set(value) => Some(value),
                        Edit::Clear => None,
                    };
                    let known = self.confirmed.get(outcome.key).map(|(seq, _)| *seq);
                    if known.is_none_or(|seq| seq < outcome.issued) {
                        if !self.issued.contains_key(outcome.key) {
                            edit_path(&mut self.patch, outcome.key, written.clone());
                        }
                        self.confirmed
                            .insert(outcome.key, (outcome.issued, written));
                    }
                }
                (_, Some(reason)) => {
                    if !latest {
                        continue;
                    }
                    let accepted = self
                        .confirmed
                        .get(outcome.key)
                        .and_then(|(_, value)| value.clone());
                    edit_path(&mut self.patch, outcome.key, accepted);
                    self.refusals.insert(outcome.key, reason);
                }
            }
        }
        self.refresh();
    }

    /// Live values for runtime keys; configured values for restart keys.
    pub(in crate::gui) fn shown(
        &self,
        key: &'static str,
        snapshot: &EngineSnapshot,
    ) -> Option<Value> {
        live(key, snapshot).or_else(|| self.configured(key))
    }

    pub(in crate::gui) fn read(
        &self,
        key: &'static str,
        snapshot: &EngineSnapshot,
    ) -> Option<ReadValue<'_>> {
        let admitted = admitted(key)?;
        let value = self.shown(key, snapshot)?;
        match admitted.shape {
            #[cfg(feature = "broadcast")]
            Shape::Text => self.text(key).map(ReadValue::Text),
            Shape::Switch => value.as_bool().map(ReadValue::Bool),
            Shape::Choice(_) => admitted
                .leaf_index(&value)
                .map(|at| ReadValue::Scalar(at.as_())),
            Shape::Integer => value.as_f64().map(ReadValue::Scalar),
        }
    }

    pub(in crate::gui) fn text(&self, key: &str) -> Option<&str> {
        self.texts.get(key).map(String::as_str)
    }

    pub(in crate::gui) fn refusal(&self, key: &str) -> &str {
        self.refusals.get(key).map_or("", String::as_str)
    }

    pub(in crate::gui) fn pending(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    pub(in crate::gui) fn plugin_head(&self, key: &str) -> bool {
        self.plugin_head.as_deref() == Some(key)
    }

    pub(in crate::gui) fn resettable(&self, snapshot: &EngineSnapshot) -> bool {
        Self::section(&self.selected).is_some_and(|section| {
            section
                .keys
                .iter()
                .any(|key| self.overridden(key, snapshot))
        })
    }

    fn overridden(&self, key: &'static str, snapshot: &EngineSnapshot) -> bool {
        if read_path(&self.patch, key).is_some() {
            return true;
        }
        match (live(key, snapshot), read_path(&self.base, key)) {
            (Some(in_force), Some(configured)) => in_force != *configured,
            _ => false,
        }
    }

    pub(in crate::gui) fn write(
        &mut self,
        key: &'static str,
        value: &WriteValue,
        snapshot: &EngineSnapshot,
    ) -> Option<Message> {
        let admitted = admitted(key)?;
        let written = encode(admitted, value, self.shown(key, snapshot).as_ref())?;
        self.refusals.remove(key);
        if admitted.class == ApplyClass::Now {
            let written = match written {
                Written::Value(value) => value,
                Written::Clear => self.startup.get(admitted.key)?.clone(),
            };
            return apply(key, &written, Mode::Ordinary);
        }
        let edit = match written {
            Written::Value(value) => {
                if let Err(reason) = admits(&self.base, &self.patch, key, &value) {
                    self.refusals.insert(admitted.key, reason);
                    return None;
                }
                edit_path(&mut self.patch, key, Some(value.clone()));
                Edit::Set(value)
            }
            Written::Clear => {
                edit_path(&mut self.patch, key, None);
                Edit::Clear
            }
        };
        let issued = self.writer.edit(admitted.key, edit);
        self.issued.insert(admitted.key, issued);
        self.refresh();
        None
    }

    pub(in crate::gui) fn reset(
        &mut self,
        section: &str,
        snapshot: &EngineSnapshot,
    ) -> Vec<Message> {
        let Some(section) = Self::section(section) else {
            return Vec::new();
        };
        let mut in_force: Vec<Message> = Vec::new();
        for key in section.keys {
            self.refusals.remove(key);
            if !self.overridden(key, snapshot) {
                continue;
            }
            edit_path(&mut self.patch, key, None);
            let issued = self.writer.edit(key, Edit::Clear);
            self.issued.insert(key, issued);
            if let Some(value) = self.configured(key) {
                in_force.extend(apply(key, &value, Mode::Reset));
            }
        }
        self.refresh();
        in_force
    }

    fn section(id: &str) -> Option<&'static Section> {
        SECTIONS.iter().find(|section| section.id == id)
    }

    fn configured(&self, key: &'static str) -> Option<Value> {
        read_path(&self.patch, key)
            .or_else(|| read_path(&self.base, key))
            .cloned()
            .or_else(|| admitted(key).map(|admitted| Value::from(admitted.default)))
    }

    fn refresh(&mut self) {
        self.texts = admitted_keys()
            .filter_map(|key| self.configured(key).map(|value| (key, spelled(&value))))
            .collect();
        self.pending = admitted_keys()
            .filter(|key| self.configured(key) != self.startup.get(key).cloned())
            .collect();
    }
}

fn admitted_keys() -> impl Iterator<Item = &'static str> {
    crate::document::preferences::KEYS
        .iter()
        .map(|admitted| admitted.key)
}

/// Whether to apply a live edit or restore startup without recording it.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Ordinary,
    Reset,
}

/// Current value of the only runtime preference.
fn live(key: &str, snapshot: &EngineSnapshot) -> Option<Value> {
    let bands: u64 = snapshot.eq_mode.bands().len().as_();
    (key == "app.eq_bands").then(|| Value::from(bands))
}

/// Applies a live value; RESET avoids recording the restored startup value.
fn apply(key: &str, value: &Value, mode: Mode) -> Option<Message> {
    let bands = value
        .as_u64()
        .and_then(|bands| usize::try_from(bands).ok())?;
    (key == "app.eq_bands").then(|| match mode {
        Mode::Ordinary => Message::SetEqMode(EqMode::from(bands)),
        Mode::Reset => Message::ResetEqMode(EqMode::from(bands)),
    })
}

/// Explicit override or return to the key owner's default.
enum Written {
    Value(Value),
    Clear,
}

fn encode(admitted: &Key, value: &WriteValue, shown: Option<&Value>) -> Option<Written> {
    match (admitted.shape, value) {
        #[cfg(feature = "broadcast")]
        (Shape::Text, WriteValue::Text(text)) => Some(Written::Value(Value::String(text.clone()))),
        (Shape::Switch, _) => shown
            .and_then(Value::as_bool)
            .map(|on| Written::Value(Value::Bool(!on))),
        (Shape::Choice(_), WriteValue::Index(at)) => match admitted.leaf_at(*at)? {
            Leaf::Unset => Some(Written::Clear),
            leaf => Some(Written::Value(Value::from(leaf))),
        },
        (Shape::Integer, WriteValue::Scalar(number)) => Some(Written::Value(integer(*number))),
        (Shape::Integer, WriteValue::Step(steps)) => {
            let current = shown?.as_f64()?;
            Some(Written::Value(integer(current + f64::from(*steps))))
        }
        _ => None,
    }
}

/// Keeps invalid numbers intact so schema refusals can explain them.
fn integer(number: f64) -> Value {
    number
        .to_u64()
        .map_or_else(|| Value::from(number), Value::from)
}

fn spelled(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(on) => on.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => format!("{other:?}"),
    }
}
