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

/// The core sections of the settings window and the preferences their rows
/// write.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, vis = "pub(in crate::gui)")]
pub(crate) struct Settings {
    /// The document the app was configured with, before any preference.
    base: Value,
    /// What the preferences owner last confirmed for a key, with the sequence
    /// that confirmed it.
    confirmed: BTreeMap<&'static str, (u64, Option<Value>)>,
    /// What the window has written, ahead of the owner's answer.
    patch: Value,
    /// What each admitted key read as when the app started, which is what the
    /// app is running with and what RESET returns to.
    startup: BTreeMap<&'static str, Value>,
    /// What each admitted key reads as text, kept so a row's entry seeds itself.
    texts: BTreeMap<&'static str, String>,
    /// Keys whose value differs from the one the app started with.
    pending: BTreeSet<&'static str>,
    /// Why the last write to a key was refused.
    refusals: BTreeMap<&'static str, String>,
    /// The section the window stands on, which its RESET acts on.
    #[field(get, vis = "pub(in crate::gui)")]
    selected: String,
    /// The newest edit the window handed the owner, per key.
    issued: BTreeMap<&'static str, u64>,
    /// The first plugin section, which the list labels.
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

    /// The section the window stands on, which the host learns from the state
    /// the document turned for itself. A host that keeps no state of its own
    /// says nothing, and the one that does has already said it.
    pub(in crate::gui) fn stand(&mut self, section: &str) {
        if self.selected == section {
            return;
        }
        self.selected.clear();
        self.selected.push_str(section);
    }

    /// Folds what the preferences owner answered back into what the window
    /// shows: a refused edit goes back to the value the owner last accepted,
    /// and an answer older than the newest edit of its key is stale.
    pub(in crate::gui) fn reconcile(&mut self) {
        for outcome in self.writer.drain() {
            match (outcome.edit, outcome.refused) {
                (edit, None) => {
                    let written = match edit {
                        Edit::Set(value) => Some(value),
                        Edit::Clear => None,
                    };
                    let known = self.confirmed.get(outcome.key).map(|(seq, _)| *seq);
                    if known.is_none_or(|seq| seq < outcome.issued) {
                        self.confirmed
                            .insert(outcome.key, (outcome.issued, written));
                    }
                }
                (_, Some(reason)) => {
                    if self.issued.get(outcome.key) != Some(&outcome.issued) {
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

    /// The value a row shows: the one in force where the app changes the key
    /// while it runs, the configured one everywhere else.
    pub(in crate::gui) fn shown(
        &self,
        key: &'static str,
        snapshot: &EngineSnapshot,
    ) -> Option<Value> {
        live(key, snapshot).or_else(|| self.configured(key))
    }

    /// What the window reads for a key, in the shape its row binds.
    pub(in crate::gui) fn read(
        &self,
        key: &'static str,
        snapshot: &EngineSnapshot,
    ) -> Option<ReadValue<'static>> {
        decode(admitted(key)?, &self.shown(key, snapshot)?)
    }

    /// What the window reads for a key as text, which is always the configured
    /// value rather than the one in force.
    pub(in crate::gui) fn text(&self, key: &str) -> Option<&str> {
        self.texts.get(key).map(String::as_str)
    }

    /// Why the last write to a key was refused, or nothing while it stands.
    pub(in crate::gui) fn refusal(&self, key: &str) -> &str {
        self.refusals.get(key).map_or("", String::as_str)
    }

    /// Whether a written value waits for the next start.
    pub(in crate::gui) fn pending(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    /// Whether the list labels this section as the head of the plugin block.
    pub(in crate::gui) fn plugin_head(&self, key: &str) -> bool {
        self.plugin_head.as_deref() == Some(key)
    }

    /// Whether the section the window stands on holds an override, and so may
    /// be reset.
    pub(in crate::gui) fn resettable(&self, snapshot: &EngineSnapshot) -> bool {
        Self::section(&self.selected).is_some_and(|section| {
            section
                .keys
                .iter()
                .any(|key| self.overridden(key, snapshot))
        })
    }

    /// Whether a key holds an override over the lower layers: a preference the
    /// store admits, or a value the app itself recorded while it ran.
    fn overridden(&self, key: &'static str, snapshot: &EngineSnapshot) -> bool {
        if read_path(&self.patch, key).is_some() {
            return true;
        }
        match (live(key, snapshot), read_path(&self.base, key)) {
            (Some(in_force), Some(configured)) => in_force != *configured,
            _ => false,
        }
    }

    /// Records what a row wrote and answers what the app must put in force.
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

    /// Clears every preference the section's rows have written and answers what
    /// the app must put back in force.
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

    /// The value the app is configured with: the preference, then the lower
    /// layers, then what the key's owner applies while no layer names it.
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

/// Whether an edit puts a value in force the way a row asks for it, or the
/// way RESET returns it to what the app started with.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Mode {
    Ordinary,
    Reset,
}

/// The value a key the app changes while it runs holds right now.
///
/// A key is `Now` only where the app already changes it at run time, so this
/// answers for the one such key today and nothing else.
fn live(key: &str, snapshot: &EngineSnapshot) -> Option<Value> {
    let bands: u64 = snapshot.eq_mode.bands().len().as_();
    (key == "app.eq_bands").then(|| Value::from(bands))
}

/// The message that puts a value of a key the app changes while it runs in
/// force. A reset asks for the startup value without recording it again.
fn apply(key: &str, value: &Value, mode: Mode) -> Option<Message> {
    let bands = value
        .as_u64()
        .and_then(|bands| usize::try_from(bands).ok())?;
    (key == "app.eq_bands").then(|| match mode {
        Mode::Ordinary => Message::SetEqMode(EqMode::from(bands)),
        Mode::Reset => Message::ResetEqMode(EqMode::from(bands)),
    })
}

fn decode(admitted: &Key, value: &Value) -> Option<ReadValue<'static>> {
    match admitted.shape {
        Shape::Switch => value.as_bool().map(ReadValue::Bool),
        Shape::Choice(_) => admitted
            .leaf_index(value)
            .map(|at| ReadValue::Scalar(at.as_())),
        Shape::Integer => value.as_u64().map(|number| ReadValue::Scalar(number.as_())),
    }
}

/// What a row wrote, which is a value the document holds or no value at all
/// when the option leaves the key to its owner.
enum Written {
    Value(Value),
    Clear,
}

fn encode(admitted: &Key, value: &WriteValue, shown: Option<&Value>) -> Option<Written> {
    match (admitted.shape, value) {
        (Shape::Switch, _) => shown
            .and_then(Value::as_bool)
            .map(|on| Written::Value(Value::Bool(!on))),
        (Shape::Choice(_), WriteValue::Index(at)) => match admitted.leaf_at(*at)? {
            Leaf::Unset => Some(Written::Clear),
            leaf => Some(Written::Value(Value::from(leaf))),
        },
        (Shape::Integer, WriteValue::Scalar(number)) => Some(Written::Value(integer(*number))),
        (Shape::Integer, WriteValue::Step(steps)) => {
            let current = shown?.as_u64()?.to_f64()?;
            Some(Written::Value(integer(current + f64::from(*steps))))
        }
        _ => None,
    }
}

/// A whole number as the document spells it, keeping a number the schema will
/// refuse so the row can say why.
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
