mod apply_class;
mod keys;

#[cfg_attr(target_arch = "wasm32", path = "web.rs")]
#[cfg_attr(not(target_arch = "wasm32"), path = "native.rs")]
mod platform;

pub use apply_class::ApplyClass;
pub(crate) use keys::{KEYS, Key, Shape, admitted};
#[cfg(not(target_arch = "wasm32"))]
pub use platform::PreferenceWriter;
pub(crate) use platform::{Preferences, admits};
use serde_yaml_ng::{Mapping, Value};

/// The two layers a settings row reads: the document the application was
/// configured with, and the preferences written over it.
#[derive(Clone)]
pub struct SettingsSource {
    /// The lower layers: the baked document and any overlay over it.
    pub base: Value,
    /// The preferences written over them.
    pub patch: Value,
}

/// Sets or clears a dotted `path` in a document tree, dropping the branch a
/// clear leaves empty.
pub(crate) fn edit_path(tree: &mut Value, path: &str, value: Option<Value>) {
    let (head, tail) = path.split_once('.').unwrap_or((path, ""));
    if !tree.is_mapping() {
        *tree = Value::Mapping(Mapping::new());
    }
    let Value::Mapping(mapping) = tree else {
        return;
    };
    let key = Value::String(head.to_string());
    if tail.is_empty() {
        if let Some(value) = value {
            mapping.insert(key, value);
        } else {
            mapping.remove(&key);
        }
    } else {
        let child = mapping
            .entry(key.clone())
            .or_insert(Value::Mapping(Mapping::new()));
        edit_path(child, tail, value);
        if child.as_mapping().is_some_and(Mapping::is_empty) {
            mapping.remove(&key);
        }
    }
}

/// The value a dotted `path` holds in a document tree.
pub(crate) fn read_path<'a>(tree: &'a Value, path: &str) -> Option<&'a Value> {
    let (head, tail) = path.split_once('.').unwrap_or((path, ""));
    let child = tree.as_mapping()?.get(Value::String(head.to_string()))?;
    if tail.is_empty() {
        Some(child)
    } else {
        read_path(child, tail)
    }
}
