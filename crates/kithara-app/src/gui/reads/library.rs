use std::{cell::OnceCell, collections::BTreeMap};

use kithara::ui::render::{Node, ReadValue, Scope, TableCell, TableRow, TreeRow};
use kithara_app_library::{PageStatus, RadioSeeds, SourceCapabilities, SourceFault};
use num_traits::AsPrimitive;

use super::value::{Value, impl_child_node};
use crate::{analysis::TrackFacts, gui::library::Library};

/// Library tree, selected source id, and Add folder visibility.
pub(super) struct LibraryNode<'a> {
    library: &'a Library,
    tree: OnceCell<Vec<TreeRow<'a>>>,
    /// No folder picker answers Add folder.
    add_folder_hidden: bool,
}

impl<'a> LibraryNode<'a> {
    pub(super) fn new(library: &'a Library, add_folder_hidden: bool) -> Self {
        Self {
            library,
            add_folder_hidden,
            tree: OnceCell::new(),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a LibraryNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let node: Box<dyn Node<'a> + 'a> = match segment {
            "tree" => Box::new(Value(ReadValue::Tree(
                self.tree.get_or_init(|| self.library.tree()),
            ))),
            "page" => Box::new(Value(ReadValue::Text(self.library.page()?))),
            "add_folder" => Box::new(AddFolderNode(self.add_folder_hidden)),
            _ => return None,
        };
        Some(node)
    }
}

#[derive(Clone, Copy)]
struct AddFolderNode(bool);

impl_child_node!(AddFolderNode, |this, segment, _scope| {
    match segment {
        "hidden" => Some(Box::new(Value(ReadValue::Bool(this.0)))),
        _ => None,
    }
});

/// Answers each source under its own key, building its rows on first read;
/// a name the shell does not own is the scoped source's read.
pub(super) struct SourcesNode<'a> {
    library: &'a Library,
    rows: Vec<OnceCell<Vec<TableRow<'a>>>>,
    facts: &'a BTreeMap<String, TrackFacts>,
}

impl<'a> SourcesNode<'a> {
    pub(super) fn new(library: &'a Library, facts: &'a BTreeMap<String, TrackFacts>) -> Self {
        Self {
            library,
            facts,
            rows: library.sources().map(|_| OnceCell::new()).collect(),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a SourcesNode<'b> {
    fn child(&self, segment: &str, scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let id = scope.get("source")?;
        let at = self.library.index_of(id)?;
        let source = self.library.source(at)?;
        if segment == "capabilities" {
            return Some(Box::new(CapabilitiesNode(source.capabilities())));
        }
        if segment == "fault" {
            let fault = source.fault();
            return Some(Box::new(FaultNode {
                fault,
                words: fault.map_or("", |fault| {
                    self.library.status_words(PageStatus::Fault(fault))
                }),
                offline: source.capabilities().offline_supported
                    && fault == Some(SourceFault::Connectivity),
            }));
        }
        if segment == "column" {
            return Some(Box::new(ColumnsNode {
                at,
                library: self.library,
            }));
        }
        let value = match segment {
            "rows" => {
                let rows: &'a [TableRow<'b>] = self.rows.get(at)?.get_or_init(|| {
                    let rows = source.rows(self.library.selected_row(at));
                    if self.facts.is_empty() {
                        return rows;
                    }
                    rows.into_iter()
                        .enumerate()
                        .map(|(index, row)| {
                            match source
                                .analysis_key(index)
                                .and_then(|key| self.facts.get(key))
                            {
                                Some(facts) => with_facts(row, facts),
                                None => row,
                            }
                        })
                        .collect()
                });
                ReadValue::Table(rows)
            }
            "status" => ReadValue::Text(self.library.status_words(source.status())),
            name => source.read(name)?,
        };
        Some(Box::new(Value(value)))
    }
}

/// A row with the cells analysis knows for its track.
fn with_facts<'a>(row: TableRow<'a>, facts: &TrackFacts) -> TableRow<'a> {
    let row = match facts.bpm {
        Some(bpm) => row.with_cell(TableCell::text("bpm", format!("{bpm:.2}"))),
        None => row,
    };
    match facts.key {
        Some(key) => row.with_cell(TableCell::text("key", key.open_key())),
        None => row,
    }
}

#[derive(Clone, Copy)]
struct ColumnsNode<'a> {
    library: &'a Library,
    at: usize,
}

impl_child_node!(ColumnsNode<'a>, |this, segment, scope| {
    if segment != "width" {
        return None;
    }
    Some(Box::new(Value(ReadValue::Scalar(
        this.library.column_width(this.at, scope.get("column")?)?,
    ))))
});

#[derive(Clone, Copy)]
struct CapabilitiesNode(SourceCapabilities);

impl_child_node!(CapabilitiesNode, |this, segment, _scope| {
    let capabilities = this.0;
    if segment == "radio" {
        return Some(Box::new(RadioNode(capabilities.radio_seeds)));
    }
    if segment == "playlist" {
        return Some(Box::new(PlaylistNode(capabilities.playlist_ops)));
    }
    let value = match segment {
        "can_search" => capabilities.can_search,
        "has_account" => capabilities.has_account,
        "supports_quality" => capabilities.supports_quality,
        "offline_supported" => capabilities.offline_supported,
        "search_hidden" => !capabilities.can_search,
        "account_hidden" => !capabilities.has_account,
        "quality_hidden" => !capabilities.supports_quality,
        _ => return None,
    };
    Some(Box::new(Value(ReadValue::Bool(value))))
});

#[derive(Clone, Copy)]
struct RadioNode(RadioSeeds);

impl_child_node!(RadioNode, |this, segment, _scope| {
    let value = match segment {
        "track" => this.0.track,
        "playlist" => this.0.playlist,
        "search" => this.0.search,
        "album" => this.0.album,
        "artist" => this.0.artist,
        _ => return None,
    };
    Some(Box::new(Value(ReadValue::Bool(value))))
});

#[derive(Clone, Copy)]
struct PlaylistNode(kithara_app_library::PlaylistOps);

impl_child_node!(PlaylistNode, |this, segment, _scope| {
    let value = match segment {
        "add_remove" => this.0.can_modify(),
        "reorder" => this.0.can_reorder(),
        _ => return None,
    };
    Some(Box::new(Value(ReadValue::Bool(value))))
});

#[derive(Clone, Copy)]
struct FaultNode<'a> {
    fault: Option<SourceFault>,
    words: &'a str,
    offline: bool,
}

impl<'a> Node<'a> for FaultNode<'a> {
    fn read(&self) -> Option<ReadValue<'a>> {
        Some(ReadValue::Text(self.words))
    }

    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let delay = match self.fault {
            Some(SourceFault::RateLimited { retry_after_secs }) => retry_after_secs,
            _ => None,
        };
        let value = match segment {
            "kind" => ReadValue::Text(self.fault.map_or("", SourceFault::kind)),
            "recoverable" => ReadValue::Bool(self.fault.is_some_and(SourceFault::recoverable)),
            "retry_after" => ReadValue::Scalar(delay.unwrap_or_default().as_()),
            "retry_after_known" => ReadValue::Bool(delay.is_some()),
            "offline" => ReadValue::Bool(self.offline),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[cfg(test)]
mod tests {
    use kithara_app_library::PlaylistOps;
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn granular_actions_follow_the_matrix_independently() {
        let node = CapabilitiesNode(SourceCapabilities {
            can_search: true,
            has_account: true,
            supports_quality: true,
            offline_supported: true,
            playlist_ops: PlaylistOps::AddRemove,
            radio_seeds: RadioSeeds {
                track: true,
                ..RadioSeeds::default()
            },
        });
        for endpoint in ["search_hidden", "account_hidden", "quality_hidden"] {
            assert_eq!(
                node.child(endpoint, Scope::default())
                    .and_then(|node| node.read()),
                Some(ReadValue::Bool(false))
            );
        }
        let playlist = node
            .child("playlist", Scope::default())
            .expect("playlist matrix");
        assert_eq!(
            playlist
                .child("add_remove", Scope::default())
                .and_then(|node| node.read()),
            Some(ReadValue::Bool(true))
        );
        assert_eq!(
            playlist
                .child("reorder", Scope::default())
                .and_then(|node| node.read()),
            Some(ReadValue::Bool(false))
        );
        let radio = node.child("radio", Scope::default()).expect("radio matrix");
        assert_eq!(
            radio
                .child("track", Scope::default())
                .and_then(|node| node.read()),
            Some(ReadValue::Bool(true))
        );
        for entity in ["playlist", "search", "album", "artist"] {
            assert_eq!(
                radio
                    .child(entity, Scope::default())
                    .and_then(|node| node.read()),
                Some(ReadValue::Bool(false))
            );
        }
    }

    #[kithara::test]
    fn rate_limited_fault_projects_retry_after_to_ui_node() {
        let node = FaultNode {
            fault: Some(SourceFault::RateLimited {
                retry_after_secs: Some(30),
            }),
            words: "Too many requests",
            offline: false,
        };
        assert_eq!(
            node.child("kind", Scope::default())
                .and_then(|child| child.read()),
            Some(ReadValue::Text("rate_limited"))
        );
        assert_eq!(
            node.child("recoverable", Scope::default())
                .and_then(|child| child.read()),
            Some(ReadValue::Bool(true))
        );
        assert_eq!(
            node.child("retry_after", Scope::default())
                .and_then(|child| child.read()),
            Some(ReadValue::Scalar(30.0))
        );
        assert_eq!(
            node.child("retry_after_known", Scope::default())
                .and_then(|child| child.read()),
            Some(ReadValue::Bool(true))
        );
    }
}
