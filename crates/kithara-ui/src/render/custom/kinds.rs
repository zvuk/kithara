use crate::render::{
    Published, UiEvent,
    custom::{CustomWidget, widget::MappedCustom},
};

/// What the application registers under one extension kind: how to build a
/// fresh widget, already speaking the document's own event vocabulary.
type Factory = Box<dyn Fn() -> Box<dyn CustomWidget<Action = Published>>>;

/// The extensions an application offers its hosts, named by kind.
///
/// One value, handed to whichever hosts draw the document, so both draw the
/// same extension for the same name. A document naming a kind absent here is
/// refused while it compiles, by [`crate::UiConfig::custom_kinds`].
#[derive(Default)]
pub struct CustomKinds {
    pub(crate) kinds: std::collections::BTreeMap<String, Factory>,
}

impl CustomKinds {
    /// The names this registry answers for, which a document can reference.
    #[must_use]
    pub fn names(&self) -> std::collections::BTreeSet<String> {
        self.kinds.keys().cloned().collect()
    }

    /// Registers `make` under `kind`, mapping what its widget recognises into
    /// the event its host is handed.
    #[must_use]
    pub fn with<Kind, Widget, Make, Map>(mut self, kind: Kind, make: Make, map: Map) -> Self
    where
        Kind: Into<String>,
        Widget: CustomWidget,
        Make: Fn() -> Widget + 'static,
        Map: Fn(Widget::Action) -> UiEvent + Clone + 'static,
    {
        self.kinds.insert(
            kind.into(),
            Box::new(move || {
                let map = map.clone();
                Box::new(MappedCustom::new(make(), move |action| {
                    Published::Host(map(action))
                }))
            }),
        );
        self
    }
}
