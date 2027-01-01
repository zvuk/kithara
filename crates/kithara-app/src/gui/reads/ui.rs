use std::cell::OnceCell;

use kithara::ui::render::{Node, ReadValue, Scope, TableCell, TableRow};

use super::value::{Value, impl_child_node};
use crate::gui::{
    open_url::OpenUrlState,
    ui::{
        cache::DeckLayout,
        modules::{Modules, States, Visibility},
        window::WindowState,
    },
};

pub(super) struct UiNode<'a> {
    states: States,
    modules: &'a Modules,
    window: &'a WindowState,
    layout: DeckLayout,
    config_path: &'a str,
    notice: Option<&'a str>,
    open_url: &'a OpenUrlState,
    recent: OnceCell<Vec<TableRow<'a>>>,
}

impl<'a> UiNode<'a> {
    pub(super) const fn new(
        layout: DeckLayout,
        modules: &'a Modules,
        window: &'a WindowState,
        config_path: &'a str,
        states: States,
        notice: Option<&'a str>,
        open_url: &'a OpenUrlState,
    ) -> Self {
        Self {
            states,
            modules,
            window,
            layout,
            config_path,
            notice,
            open_url,
            recent: OnceCell::new(),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a UiNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let this = *self;
        let node: Box<dyn Node<'a> + 'a> = match segment {
            "app" => Box::new(AppNode {
                config_path: this.config_path,
            }),
            "layout" => Box::new(LayoutNode {
                layout: this.layout,
            }),
            "layouts" => Box::new(LayoutsNode {
                layout: this.layout,
            }),
            "window" => Box::new(WindowNode {
                window: this.window,
            }),
            "module" => Box::new(ModulesNode {
                states: this.states,
                modules: this.modules,
            }),
            "band" => Box::new(BandNode {
                modules: this.modules,
            }),
            "modules" => Box::new(ModuleCountNode {
                modules: this.modules,
            }),
            "notice" => Box::new(NoticeNode {
                notice: this.notice,
            }),
            "open_url" => Box::new(OpenUrlNode {
                open_url: this.open_url,
                recent: this
                    .recent
                    .get_or_init(|| {
                        this.open_url
                            .recent()
                            .iter()
                            .map(|url| {
                                TableRow::new(vec![TableCell::text("url", url.as_str())], false)
                            })
                            .collect()
                    })
                    .as_slice(),
            }),
            _ => return None,
        };
        Some(node)
    }
}

#[derive(Clone, Copy)]
struct AppNode<'a> {
    config_path: &'a str,
}

impl_child_node!(AppNode<'a>, |this, segment, _scope| {
    let value = match segment {
        "version" => ReadValue::Text(env!("CARGO_PKG_VERSION")),
        "config_path" => ReadValue::Text(this.config_path),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct WindowNode<'a> {
    window: &'a WindowState,
}

impl_child_node!(WindowNode<'a>, |this, segment, scope| {
    let only = scope.get("window") == Some("1");
    let value = match segment {
        "count" => ReadValue::Text("1 WINDOW"),
        "active" => ReadValue::Bool(only),
        "close_hidden" => ReadValue::Bool(true),
        "chrome_hidden" => ReadValue::Bool(this.window.chrome_hidden()),
        "title" => ReadValue::Text(this.window.title()),
        "caption" => ReadValue::Text(this.window.caption()),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct LayoutNode {
    layout: DeckLayout,
}

impl<'a> Node<'a> for LayoutNode {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "selected" => ReadValue::Bool(self.is_selected(scope)),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

impl LayoutNode {
    fn is_selected(self, scope: Scope<'_>) -> bool {
        scope
            .get("layout")
            .and_then(|decks| decks.parse().ok())
            .and_then(DeckLayout::from_decks)
            == Some(self.layout)
    }
}

#[derive(Clone, Copy)]
struct LayoutsNode {
    layout: DeckLayout,
}

impl<'a> Node<'a> for LayoutsNode {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "active" => ReadValue::Text(self.layout.label()),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
struct ModulesNode<'a> {
    states: States,
    modules: &'a Modules,
}

impl_child_node!(ModulesNode<'a>, |this, segment, scope| {
    let value = match segment {
        "state" => {
            let module = scope.get("module")?;
            ReadValue::Text(this.state(module)?.label())
        }
        "on" => ReadValue::Bool(this.is_on(scope)),
        "hidden" => ReadValue::Bool(this.is_hidden(scope)),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

impl ModulesNode<'_> {
    /// The band draws the overview while MASTER has room, so one of the two
    /// panes stands.
    fn is_hidden(self, scope: Scope<'_>) -> bool {
        let shared = self.state("master") == Some(Visibility::Shown);
        match scope.get("module") {
            Some("master") => !shared,
            Some("ov") if shared => true,
            _ => !self.is_on(scope),
        }
    }

    fn is_on(self, scope: Scope<'_>) -> bool {
        scope
            .get("module")
            .is_some_and(|module| self.modules.is_on(module))
    }

    fn state(self, module: &str) -> Option<Visibility> {
        let index = Modules::ALL.iter().position(|key| *key == module)?;
        Some(self.states[index])
    }
}

#[derive(Clone, Copy)]
struct BandNode<'a> {
    modules: &'a Modules,
}

impl_child_node!(BandNode<'a>, |this, segment, scope| {
    let front = this.modules.front();
    let value = match segment {
        "front" => ReadValue::Text(front),
        "rail_hidden" => ReadValue::Bool(!this.modules.is_on("ov")),
        "selected" => ReadValue::Bool(scope.get("module") == Some(front)),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct ModuleCountNode<'a> {
    modules: &'a Modules,
}

impl<'a> Node<'a> for ModuleCountNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "count" => ReadValue::Text(self.modules.count()),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[derive(Clone, Copy)]
struct NoticeNode<'a> {
    notice: Option<&'a str>,
}

impl_child_node!(NoticeNode<'a>, |this, segment, _scope| {
    let notice = this.notice;
    let value = match segment {
        "hidden" => ReadValue::Bool(notice.is_none()),
        "text" => ReadValue::Text(notice.unwrap_or("")),
        _ => return None,
    };
    Some(Box::new(Value(value)))
});

#[derive(Clone, Copy)]
struct OpenUrlNode<'a> {
    open_url: &'a OpenUrlState,
    recent: &'a [TableRow<'a>],
}

impl_child_node!(OpenUrlNode<'a>, |this, segment, _scope| {
    let open_url = this.open_url;
    let node: Box<dyn Node<'a> + 'a> = match segment {
        "open" => Box::new(Value(ReadValue::Bool(open_url.open()))),
        "input" => Box::new(Value(ReadValue::Text(open_url.input().as_str()))),
        "error_hidden" => Box::new(Value(ReadValue::Bool(open_url.error().is_none()))),
        "error" => Box::new(Value(ReadValue::Text(
            open_url.error().as_deref().unwrap_or(""),
        ))),
        "deck_a" => Box::new(Value(ReadValue::Bool(open_url.target_deck() == "a"))),
        "deck_b" => Box::new(Value(ReadValue::Bool(open_url.target_deck() == "b"))),
        "recent" => Box::new(Value(ReadValue::Table(this.recent))),
        _ => return None,
    };
    Some(node)
});
