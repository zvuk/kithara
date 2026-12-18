use std::{collections::BTreeMap, path::Path};

use kithara::ui::{
    error::UiDocError,
    render::{TreeRow, WriteValue},
    text::TextDoc,
};
use kithara_app_library::{
    BranchNode, LibrarySource, PageStatus, RefusalReason, Registration, SourceFault, worded,
};

/// The library shell: sources, selection, expanded nodes and page states.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(in crate::gui) struct Library {
    sources: Vec<Mounted>,
    statuses: StatusWords,
    expanded: Vec<NodeAt>,
    selected: Option<NodeAt>,
}

struct Mounted {
    source: Box<dyn LibrarySource>,
    row: Option<String>,
    widths: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct NodeAt {
    source: usize,
    key: String,
}

impl NodeAt {
    fn is(&self, source: usize, key: &str) -> bool {
        self.source == source && self.key == key
    }
}

/// The catalog's words for every page state, taken when the shell mounts.
struct StatusWords {
    empty: String,
    loading: String,
    faults: FaultWords,
}

/// The catalog's deterministic wording for source fault categories.
struct FaultWords {
    auth_required: String,
    auth_expired: String,
    connectivity: String,
    rate_limited: String,
    service_refused: String,
    network_refused: String,
    unavailable: String,
    drm_key_refused: String,
    unsupported_range: String,
    unsupported_media: String,
    unsupported: String,
    cancelled: String,
    invalid_input: String,
}

impl StatusWords {
    fn new(text: &TextDoc) -> Result<Self, UiDocError> {
        Ok(Self {
            empty: worded(text, "library.status.empty", "source.status")?,
            loading: worded(text, "library.status.loading", "source.status")?,
            faults: FaultWords::new(text)?,
        })
    }

    fn of(&self, status: PageStatus) -> &str {
        match status {
            PageStatus::Ready => "",
            PageStatus::Loading => &self.loading,
            PageStatus::Empty => &self.empty,
            PageStatus::Fault(fault) => self.faults.of(fault),
        }
    }
}

impl FaultWords {
    fn new(text: &TextDoc) -> Result<Self, UiDocError> {
        Ok(Self {
            auth_required: worded(text, "library.fault.auth_required", "source.status")?,
            auth_expired: worded(text, "library.fault.auth_expired", "source.status")?,
            connectivity: worded(text, "library.fault.connectivity", "source.status")?,
            rate_limited: worded(text, "library.fault.rate_limited", "source.status")?,
            service_refused: worded(text, "library.fault.service_refused", "source.status")?,
            network_refused: worded(text, "library.fault.network_refused", "source.status")?,
            unavailable: worded(text, "library.fault.unavailable", "source.status")?,
            drm_key_refused: worded(text, "library.fault.drm_key_refused", "source.status")?,
            unsupported_range: worded(text, "library.fault.unsupported_range", "source.status")?,
            unsupported_media: worded(text, "library.fault.unsupported_media", "source.status")?,
            unsupported: worded(text, "library.fault.unsupported", "source.status")?,
            cancelled: worded(text, "library.fault.cancelled", "source.status")?,
            invalid_input: worded(text, "library.fault.invalid_input", "source.status")?,
        })
    }

    fn of(&self, fault: SourceFault) -> &str {
        match fault {
            SourceFault::AuthRequired => &self.auth_required,
            SourceFault::AuthExpired => &self.auth_expired,
            SourceFault::Connectivity => &self.connectivity,
            SourceFault::RateLimited { .. } => &self.rate_limited,
            SourceFault::Refused(RefusalReason::ServiceRefused) => &self.service_refused,
            SourceFault::Refused(RefusalReason::Network) => &self.network_refused,
            SourceFault::Refused(RefusalReason::Unavailable) => &self.unavailable,
            SourceFault::DrmKeyRefused => &self.drm_key_refused,
            SourceFault::UnsupportedRange => &self.unsupported_range,
            SourceFault::UnsupportedMedia => &self.unsupported_media,
            SourceFault::Unsupported(_) => &self.unsupported,
            SourceFault::Cancelled => &self.cancelled,
            SourceFault::InvalidInput => &self.invalid_input,
        }
    }
}

struct Shown<'a> {
    source: usize,
    node: &'a BranchNode,
    row: TreeRow<'a>,
}

impl Library {
    pub(in crate::gui) fn new(
        registered: Vec<Registration>,
        text: &TextDoc,
    ) -> Result<Self, UiDocError> {
        let sources = registered
            .into_iter()
            .map(|source| {
                source.build(text).map(|source| Mounted {
                    source,
                    row: None,
                    widths: BTreeMap::new(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut library = Self {
            sources,
            statuses: StatusWords::new(text)?,
            expanded: Vec::new(),
            selected: None,
        };
        let mut path: Vec<String> = Vec::new();
        let mut node = library.sources.first().map(|source| source.source.branch());
        while let Some(branch) = node {
            path.push(branch.key.clone());
            node = branch.children.first();
        }
        let roots: Vec<NodeAt> = library
            .sources
            .iter()
            .enumerate()
            .filter(|(_, source)| {
                source.source.branch().unlisted || !source.source.branch().children.is_empty()
            })
            .map(|(source, mounted)| NodeAt {
                source,
                key: mounted.source.branch().key.clone(),
            })
            .collect();
        for root in roots {
            library.open(root);
        }
        if let Some(leaf) = path.pop() {
            for key in path.into_iter().skip(1) {
                library.open(NodeAt { key, source: 0 });
            }
            library.select_at(NodeAt {
                source: 0,
                key: leaf,
            });
        }
        Ok(library)
    }

    fn at(&self, row: usize) -> Option<NodeAt> {
        self.shown().into_iter().nth(row).map(|shown| NodeAt {
            source: shown.source,
            key: shown.node.key.clone(),
        })
    }

    pub(in crate::gui) fn column_width(&self, source: usize, column: &str) -> Option<f64> {
        self.sources.get(source)?.widths.get(column).copied()
    }

    pub(in crate::gui) fn index_of(&self, id: &str) -> Option<usize> {
        self.sources
            .iter()
            .position(|mounted| mounted.source.id() == id)
    }

    fn open(&mut self, at: NodeAt) {
        if let Some(source) = self.sources.get_mut(at.source) {
            source.source.expand(&at.key);
        }
        self.expanded.push(at);
    }

    pub(in crate::gui) fn page(&self) -> Option<&str> {
        let selected = self.selected.as_ref()?;
        Some(self.sources.get(selected.source)?.source.id())
    }

    fn push<'a>(
        &'a self,
        out: &mut Vec<Shown<'a>>,
        source: usize,
        node: &'a BranchNode,
        depth: u8,
    ) {
        let open = self.expanded.iter().any(|at| at.is(source, &node.key));
        out.push(Shown {
            source,
            node,
            row: TreeRow {
                label: &node.label,
                depth,
                icon: node.icon,
                count: node.count,
                expanded: (node.unlisted || !node.children.is_empty()).then_some(open),
                page: node.page,
                muted: false,
                selected: self
                    .selected
                    .as_ref()
                    .is_some_and(|at| at.is(source, &node.key)),
            },
        });
        if open {
            for child in &node.children {
                self.push(out, source, child, depth.saturating_add(1));
            }
        }
    }

    /// Resolves a track stream through its owning mounted source, if any.
    pub(in crate::gui) fn resolve_stream(
        &self,
        track: &kithara_app_library::Playable,
        quality: Option<&str>,
    ) -> Option<Result<kithara_app_library::ResolvedStream, crate::catalog::CatalogError>> {
        let identity = track.identity.as_deref()?;
        let mounted = self.sources.iter().find(|mounted| {
            identity
                .strip_prefix(mounted.source.id())
                .is_some_and(|rest| rest.starts_with(':'))
        })?;
        Some(crate::catalog::resolve_from_source(
            mounted.source.as_ref(),
            identity,
            quality,
        ))
    }

    pub(in crate::gui) fn select(&mut self, row: usize) {
        if let Some(at) = self.at(row) {
            self.select_at(at);
        }
    }

    fn select_at(&mut self, at: NodeAt) {
        if let Some(source) = self.sources.get_mut(at.source) {
            source.source.select(&at.key);
        }
        if self.selected.as_ref() != Some(&at)
            && let Some(mounted) = self.sources.get_mut(at.source)
        {
            mounted.row = None;
        }
        self.selected = Some(at);
    }

    pub(in crate::gui) fn select_row(&mut self, id: &str, row: usize) {
        let Some(at) = self.index_of(id) else {
            return;
        };
        let key = self.sources[at].source.row_key(row).map(str::to_owned);
        self.sources[at].row = key;
    }

    pub(in crate::gui) fn set_column_width(&mut self, source: &str, column: &str, width: f64) {
        if !width.is_finite() || width <= 0.0 {
            return;
        }
        if let Some(at) = self.index_of(source) {
            self.sources[at].widths.insert(column.to_owned(), width);
        }
    }

    fn shown(&self) -> Vec<Shown<'_>> {
        let mut out = Vec::new();
        for (at, source) in self.sources.iter().enumerate() {
            self.push(&mut out, at, source.source.branch(), 0);
        }
        out
    }

    pub(in crate::gui) fn status_words(&self, status: PageStatus) -> &str {
        self.statuses.of(status)
    }

    pub(in crate::gui) fn tick(&mut self) {
        for source in &mut self.sources {
            source.source.tick();
        }
    }

    /// Adds a committed recording to the startup listing.
    pub(in crate::gui) fn register_recording(&mut self, path: &Path) -> bool {
        let url = path.display().to_string();
        if url.is_empty() {
            return false;
        }
        let before = self.startup_count();
        self.write(
            super::startup::StartupSource::ID,
            "add",
            &WriteValue::Text(url),
        );
        self.startup_count() > before
    }

    fn startup_count(&self) -> u32 {
        self.index_of(super::startup::StartupSource::ID)
            .and_then(|at| self.sources.get(at))
            .and_then(|mounted| mounted.source.branch().children.first())
            .and_then(|child| child.count)
            .unwrap_or(0)
    }

    pub(in crate::gui) fn toggle(&mut self, row: usize) {
        let Some(at) = self.at(row) else {
            return;
        };
        if let Some(index) = self.expanded.iter().position(|open| *open == at) {
            self.expanded.swap_remove(index);
            return;
        }
        self.open(at);
    }

    pub(in crate::gui) fn tree(&self) -> Vec<TreeRow<'_>> {
        self.shown().into_iter().map(|shown| shown.row).collect()
    }

    /// Hands a write the source's page declares to that source.
    pub(in crate::gui) fn write(&mut self, id: &str, endpoint: &str, value: &WriteValue) {
        if let Some(at) = self.index_of(id) {
            self.sources[at].source.write(endpoint, value);
        }
    }

    delegate::delegate! {
        to self.sources {
            #[expr(Some($?.source.as_ref()))]
            #[call(get)]
            pub(in crate::gui) fn source(&self, index: usize) -> Option<&dyn LibrarySource>;
            #[expr($?.row.as_deref())]
            #[call(get)]
            pub(in crate::gui) fn selected_row(&self, at: usize) -> Option<&str>;
            #[expr($.map(|mounted| mounted.source.as_ref()))]
            #[call(iter)]
            pub(in crate::gui) fn sources(&self) -> impl Iterator<Item = &dyn LibrarySource>;
        }
    }
}
