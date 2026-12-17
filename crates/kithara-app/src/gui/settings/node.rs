use kithara::ui::{
    render::{Node, ReadValue, Scope},
    view::ViewState,
};

use crate::{
    document::preferences::admitted,
    engine::EngineSnapshot,
    gui::settings::{Settings, sections},
};

/// The state the settings window turns its section pages on.
pub(in crate::gui) const SECTION: &str = "/settings-section";

/// What `settings.*` answers, one node per endpoint family.
pub(in crate::gui) struct SettingsNode<'a> {
    settings: &'a Settings,
    snapshot: &'a EngineSnapshot,
    view: &'a ViewState,
}

impl<'a> SettingsNode<'a> {
    pub(in crate::gui) fn new(
        settings: &'a Settings,
        snapshot: &'a EngineSnapshot,
        view: &'a ViewState,
    ) -> Self {
        Self {
            settings,
            snapshot,
            view,
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a SettingsNode<'b> {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let key = scope.get("key");
        let admitted = key.and_then(admitted).map(|admitted| admitted.key);
        let answer: Option<ReadValue<'a>> = match segment {
            "value" => self.settings.read(admitted?, self.snapshot),
            "text" => Some(ReadValue::Text(self.settings.text(admitted?)?)),
            "refusal" => Some(ReadValue::Text(self.settings.refusal(admitted?))),
            "restart_pending" => Some(ReadValue::Bool(self.settings.pending(admitted?))),
            "plugin_label_hidden" => Some(ReadValue::Bool(!self.settings.plugin_head(key?))),
            "reset_enabled" => Some(ReadValue::Bool(
                self.settings.resettable(
                    self.view
                        .page(SECTION)
                        .unwrap_or_else(|| sections::opening()),
                    self.snapshot,
                ),
            )),
            _ => None,
        };
        Some(Box::new(SettingsLeaf(answer)))
    }
}

/// A prepared answer, which the deeper segments of a key's endpoint id walk
/// through untouched.
struct SettingsLeaf<'a>(Option<ReadValue<'a>>);

impl<'a> Node<'a> for SettingsLeaf<'a> {
    fn child(&self, _segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        Some(Box::new(Self(self.0.clone())))
    }

    fn read(&self) -> Option<ReadValue<'a>> {
        self.0.clone()
    }
}
