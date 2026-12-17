//! The settings window's owner: the core sections the window lists ahead of the
//! plugins, and the keyed preference endpoints every row binds to.

mod node;
pub(in crate::gui) mod sections;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

use std::collections::{BTreeMap, BTreeSet};

use kithara::ui::render::{ReadValue, WriteValue};
pub(in crate::gui) use node::{SECTION, SettingsNode};
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::gui) use platform::Writer;
pub(in crate::gui) use sections::{SECTIONS, Section};
use serde_yaml_ng::Value;

use crate::{
    deck::EqMode,
    document::{
        SettingsSource,
        preferences::{ApplyClass, KEYS, Key, Shape, admits, admitted, edit_path, read_path},
    },
    engine::EngineSnapshot,
    gui::message::Message,
};

/// The core sections of the settings window and the preferences their rows
/// write.
pub(in crate::gui) struct Settings {
    /// The document the app was configured with, before any preference.
    base: Value,
    /// The preferences written over it, as the window has written them.
    patch: Value,
    /// What each admitted key reads as text, kept so a row's entry seeds itself.
    texts: BTreeMap<&'static str, String>,
    /// Keys whose value waits for the next start.
    pending: BTreeSet<&'static str>,
    /// Why the last write to a key was refused.
    refusals: BTreeMap<&'static str, String>,
    /// The first plugin section, which the list labels.
    plugin_head: Option<String>,
    writer: platform::Writer,
}

impl Settings {
    pub(in crate::gui) fn new(source: SettingsSource, writer: platform::Writer) -> Self {
        let mut settings = Self {
            base: source.base,
            patch: source.patch,
            texts: BTreeMap::new(),
            pending: BTreeSet::new(),
            refusals: BTreeMap::new(),
            plugin_head: None,
            writer,
        };
        settings.refresh();
        settings
    }

    /// Names the first plugin section, which the list labels.
    pub(in crate::gui) fn with_plugin_head(mut self, plugin_head: Option<String>) -> Self {
        self.plugin_head = plugin_head;
        self
    }

    /// The value a row shows: the one in force where the app changes the key
    /// while it runs, the configured one everywhere else.
    pub(in crate::gui) fn shown(&self, key: &'static str, snapshot: &EngineSnapshot) -> Option<Value> {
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

    /// Whether a section holds a preference, and so may be reset.
    pub(in crate::gui) fn resettable(&self, section: &str, snapshot: &EngineSnapshot) -> bool {
        self.section(section)
            .is_some_and(|section| section.keys.iter().any(|key| self.written(key, snapshot)))
    }

    /// Whether the list labels this section as the head of the plugin block.
    pub(in crate::gui) fn plugin_head(&self, key: &str) -> bool {
        self.plugin_head.as_deref() == Some(key)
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
            return apply(key, &written);
        }
        match admits(&self.base, &self.patch, key, &written) {
            Ok(()) => {
                edit_path(&mut self.patch, key, Some(written.clone()));
                self.pending.insert(admitted.key);
                self.writer.set(admitted.key, &written);
                self.refresh();
                None
            }
            Err(reason) => {
                self.refusals.insert(admitted.key, reason);
                None
            }
        }
    }

    /// Clears every preference the section's rows have written and answers what
    /// the app must put back in force.
    pub(in crate::gui) fn reset(&mut self, section: &str) -> Vec<Message> {
        let Some(section) = self.section(section) else {
            return Vec::new();
        };
        let mut in_force = Vec::new();
        for key in section.keys {
            edit_path(&mut self.patch, key, None);
            self.pending.remove(key);
            self.refusals.remove(key);
            self.writer.clear(key);
            if let Some(configured) = self.configured(key) {
                in_force.extend(apply(key, &configured));
            }
        }
        self.refresh();
        in_force
    }

    fn section(&self, id: &str) -> Option<&'static Section> {
        SECTIONS.iter().find(|section| section.id == id)
    }

    /// The value the app is configured with: the preference, then the lower
    /// layers, then what the key's owner applies while no layer names it.
    fn configured(&self, key: &'static str) -> Option<Value> {
        read_path(&self.patch, key)
            .or_else(|| read_path(&self.base, key))
            .cloned()
            .or_else(|| admitted(key).map(|admitted| admitted.default.value()))
    }

    /// Whether a key holds a preference, which the app's own writes count as.
    fn written(&self, key: &'static str, snapshot: &EngineSnapshot) -> bool {
        if read_path(&self.patch, key).is_some() {
            return true;
        }
        match (live(key, snapshot), self.configured(key)) {
            (Some(in_force), Some(configured)) => in_force != configured,
            _ => false,
        }
    }

    fn refresh(&mut self) {
        self.texts = KEYS
            .iter()
            .filter_map(|admitted| {
                let value = self.configured(admitted.key)?;
                Some((admitted.key, spelled(&value)))
            })
            .collect();
    }
}

/// The value a key the app changes while it runs holds right now.
///
/// A key is `Now` only where the app already changes it at run time, so this
/// answers for the one such key today and nothing else.
fn live(key: &str, snapshot: &EngineSnapshot) -> Option<Value> {
    (key == "app.eq_bands").then(|| Value::from(snapshot.eq_mode.bands().len()))
}

/// The message that puts a value of a key the app changes while it runs in force.
fn apply(key: &str, value: &Value) -> Option<Message> {
    (key == "app.eq_bands")
        .then(|| Message::SetEqMode(EqMode::from(value.as_u64().unwrap_or_default() as usize)))
}

fn decode(admitted: &Key, value: &Value) -> Option<ReadValue<'static>> {
    match admitted.shape {
        Shape::Switch => value.as_bool().map(ReadValue::Bool),
        Shape::Choice(_) => admitted
            .leaf_index(value)
            .map(|at| ReadValue::Scalar(at as f64)),
        Shape::Integer => value
            .as_u64()
            .map(|number| ReadValue::Scalar(number as f64)),
    }
}

fn encode(admitted: &Key, value: &WriteValue, shown: Option<&Value>) -> Option<Value> {
    match (admitted.shape, value) {
        (Shape::Switch, _) => shown.and_then(Value::as_bool).map(|on| Value::Bool(!on)),
        (Shape::Choice(_), WriteValue::Index(at)) => admitted.leaf_value(*at),
        (Shape::Integer, WriteValue::Scalar(number)) => Some(
            if number.fract() == 0.0 && *number >= 0.0 && *number <= u64::MAX as f64 {
                Value::from(*number as u64)
            } else {
                Value::from(*number)
            },
        ),
        _ => None,
    }
}

fn spelled(value: &Value) -> String {
    match value {
        Value::Bool(on) => on.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => format!("{other:?}"),
    }
}
