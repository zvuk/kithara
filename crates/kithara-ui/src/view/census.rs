use std::collections::{BTreeMap, BTreeSet};

use kithara_platform::sync::Arc;

#[cfg(any(feature = "iced", feature = "masonry"))]
use crate::render::ControlAction;
use crate::{
    error::UiDocError,
    expand::{ControlSite, scoped_key},
    geom::Rect,
    ids::SourceUri,
    interact::recognizers::Edge,
    module::{BindingRef, ControlNode, ViewSet},
    validate::{Gesture, column_writes, primary, write_slots},
    view::ViewState,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from_ref = Write)]
#[non_exhaustive]
pub enum ViewWrite<'a> {
    Flag(#[mirror(copy)] ViewSet),
    Page(#[mirror(as_ref)] &'a str),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Write {
    Flag(ViewSet),
    Page(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Target {
    View(String, Write),
    Endpoint(Declared),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Declared {
    pub(super) key: String,
    pub(super) edge: Option<(Edge, String)>,
    pub(super) close: Option<String>,
}

/// Where one page-turning state stood when a screen was compiled.
///
/// A screen shows its state's page, or the initial page when unset.
/// Both values stay so cache lookups match unset state with the initial
/// page.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PageStanding {
    /// Every page the screen offers. Harnesses read allowed targets from
    /// the document instead of a separate list.
    pub offered: BTreeSet<String>,
    pub initial: String,
    /// The page that picked this screen. A selection picks none: it turns on
    /// the screen it stands on.
    pub shown: Option<String>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Routes(BTreeMap<String, BTreeMap<Gesture, Target>>);

/// Where each press writes, by the path of the control that publishes it.
///
/// Hosts check this map before notifying the application. Document
/// state transitions need no application code.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewWrites {
    pub(crate) routes: Arc<Routes>,
    popovers: BTreeMap<String, BTreeSet<String>>,
    pages: BTreeMap<String, PageStanding>,
    named: BTreeSet<String>,
}

impl ViewWrites {
    #[cfg(feature = "iced")]
    pub(crate) fn popover_open(&self, view: &ViewState) -> bool {
        self.popovers.keys().any(|key| view.flag(key))
    }

    pub(crate) fn declares(&self, key: &str) -> bool {
        self.routes
            .0
            .values()
            .flat_map(BTreeMap::values)
            .any(|target| matches!(target, Target::Endpoint(declared) if declared.key == key))
    }

    /// Closes a popover when none of its modules fit after a resize.
    pub fn dismiss_unplaced<'a, F>(&self, view: &mut ViewState, layout: F)
    where
        F: FnOnce(&ViewState) -> Vec<(&'a str, Rect)>,
    {
        if !self.popovers.keys().any(|state| view.flag(state)) {
            return;
        }
        let placed = layout(view);
        for (state, modules) in &self.popovers {
            if view.flag(state) && !placed.iter().any(|(name, _)| modules.contains(*name)) {
                view.set(state, ViewSet::Off);
            }
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.0.is_empty()
    }

    /// Every state this screen names, on either side.
    #[must_use]
    pub const fn named(&self) -> &BTreeSet<String> {
        &self.named
    }

    /// Where every page-turning state stood when this screen was compiled.
    #[must_use]
    pub const fn pages(&self) -> &BTreeMap<String, PageStanding> {
        &self.pages
    }

    /// The page a state selects on this screen. Uses the selected page,
    /// or the initial page if unset.
    #[must_use]
    pub fn standing<'a>(&'a self, view: &'a ViewState, state: &str) -> Option<&'a str> {
        let at = self.pages.get(state)?;
        Some(view.page(state).unwrap_or(&at.initial))
    }

    /// The endpoint a gesture of `action` on the control at `path` writes to.
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn endpoint(&self, path: &str, action: &ControlAction) -> Option<&str> {
        match self.routes.target(path, action.gesture())? {
            Target::Endpoint(declared) => Some(declared.key.as_str()),
            Target::View(..) => None,
        }
    }
}

impl Routes {
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn selects_page(&self, path: &str) -> bool {
        matches!(
            self.target(path, Gesture::Press),
            Some(Target::View(_, Write::Page(_)))
        )
    }

    pub(super) fn target(&self, path: &str, gesture: Gesture) -> Option<&Target> {
        self.0.get(path)?.get(&gesture)
    }
}

pub(crate) struct Tabs<'a> {
    pub(crate) origin: &'a SourceUri,
    pub(crate) initial: &'a str,
    pub(crate) path: &'a str,
    pub(crate) shown: Option<&'a str>,
    pub(crate) state: &'a str,
    pub(crate) pages: BTreeSet<String>,
}

impl<'a> Tabs<'a> {
    fn selected(site: ControlSite<'a>, origin: &'a SourceUri) -> Option<Self> {
        let (Some(first), Some(BindingRef::Page { id, name: None })) =
            (site.fills.first(), site.read)
        else {
            return None;
        };
        Some(Self {
            origin,
            initial: &first.key,
            path: site.path,
            shown: None,
            state: &id.0,
            pages: site.fills.iter().map(|fill| fill.key.clone()).collect(),
        })
    }
}

struct Named {
    origin: SourceUri,
    page: String,
    path: String,
    state: String,
}

/// What one document says about the states it names, gathered while it expands.
///
/// A state written but never read indicates a typo. Read-only states
/// are allowed because the application can update them directly.
#[derive(Default)]
pub(crate) struct Census {
    declared: BTreeMap<String, BTreeSet<String>>,
    origin: BTreeMap<String, (SourceUri, String)>,
    pages: BTreeMap<String, PageStanding>,
    writes: BTreeMap<String, BTreeMap<Gesture, Target>>,
    popovers: BTreeMap<String, BTreeSet<String>>,
    read: BTreeSet<String>,
    named: Vec<Named>,
    knobs: BTreeMap<String, SourceUri>,
    occurrences: BTreeMap<String, Vec<String>>,
    unbound: BTreeMap<(String, Gesture), SourceUri>,
}

impl Census {
    fn bind(
        &mut self,
        path: String,
        origin: &SourceUri,
        gesture: Gesture,
        target: Target,
    ) -> Result<(), UiDocError> {
        let writes = self.writes.entry(path.clone()).or_default();
        if writes.get(&gesture).is_some_and(|prior| *prior != target) {
            return Err(UiDocError::ConflictingWrite {
                origin: origin.clone(),
                path,
            });
        }
        writes.insert(gesture, target);
        Ok(())
    }

    fn check_knobs(&self) -> Result<(), UiDocError> {
        for (path, origin) in &self.knobs {
            let Some(routes) = self.occurrences.get(path) else {
                continue;
            };
            let mut targets = BTreeMap::new();
            for route in std::iter::once(path).chain(routes) {
                for (gesture, target) in self.writes.get(route).into_iter().flatten() {
                    if targets
                        .insert(*gesture, target)
                        .is_some_and(|prior| prior != target)
                    {
                        return Err(UiDocError::ConflictingWrite {
                            origin: origin.clone(),
                            path: path.clone(),
                        });
                    }
                }
            }
            if std::iter::once(path).chain(routes).any(|route| {
                targets
                    .keys()
                    .any(|gesture| self.unbound.contains_key(&(route.clone(), *gesture)))
            }) {
                return Err(UiDocError::ConflictingWrite {
                    origin: origin.clone(),
                    path: path.clone(),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<ViewWrites, UiDocError> {
        self.check_knobs()?;
        for ((path, gesture), origin) in self.unbound {
            if self
                .writes
                .get(&path)
                .is_some_and(|writes| writes.contains_key(&gesture))
            {
                return Err(UiDocError::ConflictingWrite { origin, path });
            }
        }
        if let Some(named) = self.named.iter().find(|named| {
            !self
                .declared
                .get(&named.state)
                .is_some_and(|pages| pages.contains(&named.page))
        }) {
            return Err(UiDocError::UnknownPage {
                origin: named.origin.clone(),
                id: named.state.clone(),
                page: named.page.clone(),
                path: named.path.clone(),
            });
        }
        if let Some((state, (origin, path))) = self
            .origin
            .iter()
            .find(|(state, _)| !self.read.contains(*state))
        {
            return Err(UiDocError::UnreadState {
                origin: origin.clone(),
                id: state.clone(),
                path: path.clone(),
            });
        }
        let named = self
            .read
            .iter()
            .cloned()
            .chain(self.writes.values().flat_map(BTreeMap::values).filter_map(
                |target| match target {
                    Target::View(state, _) => Some(state.clone()),
                    Target::Endpoint(_) => None,
                },
            ))
            .collect();
        Ok(ViewWrites {
            named,
            routes: Arc::new(Routes(self.writes)),
            popovers: self.popovers,
            pages: self.pages,
        })
    }

    pub(crate) fn note_pages(&mut self, tabs: Tabs<'_>) {
        let pages = tabs.pages;
        self.read.insert(tabs.state.to_owned());
        self.declared
            .entry(tabs.state.to_owned())
            .or_default()
            .extend(pages.iter().cloned());
        self.origin
            .entry(tabs.state.to_owned())
            .or_insert_with(|| (tabs.origin.clone(), tabs.path.to_owned()));
        self.pages.insert(
            tabs.state.to_owned(),
            PageStanding {
                initial: tabs.initial.to_owned(),
                offered: pages,
                shown: tabs.shown.map(str::to_owned),
            },
        );
    }

    pub(crate) fn note_read(&mut self, path: &str, binding: &BindingRef, origin: &SourceUri) {
        if let BindingRef::Page { id, name: None } = binding {
            self.read.insert(id.0.clone());
        } else if let Some((state, _)) = self.view_target(path, binding, origin) {
            self.read.insert(state);
        }
    }

    /// Notes every binding one control site carries.
    ///
    /// A popover dismisses itself on its own path, so the state it reads for whether it stands open
    /// is the same state that dismissal shuts.
    pub(crate) fn note_site(
        &mut self,
        site: ControlSite<'_>,
        instance: &str,
        origin: &SourceUri,
        route: &str,
    ) -> Result<(), UiDocError> {
        if matches!(site.control, ControlNode::Knob { .. }) {
            self.knobs.insert(site.path.to_owned(), origin.clone());
        } else if route != site.path {
            self.occurrences
                .entry(site.path.to_owned())
                .or_default()
                .push(route.to_owned());
        }
        if let Some(selection) = Tabs::selected(site, origin) {
            self.note_pages(selection);
        }
        for binding in [
            site.read,
            site.active,
            site.color_read,
            site.columns_state,
            site.disabled,
            site.hint,
            site.status,
            site.query,
            site.scope,
            site.mode,
            site.zoom,
        ]
        .into_iter()
        .flatten()
        {
            self.note_read(site.path, binding, origin);
        }
        let interval = site.read.and_then(endpoint_key);
        let close = match site.shuts {
            Some(BindingRef::View { id, .. }) => Some(id.0.clone()),
            _ => None,
        };
        let site = ControlSite {
            path: route,
            ..site
        };
        if let Some(gesture) = unbound_gesture(site) {
            self.note_unbound(site.path.to_owned(), gesture, origin);
        }
        for slot in write_slots(site) {
            let path = slot.child.map_or_else(
                || site.path.to_owned(),
                |child| format!("{}/{child}", site.path),
            );
            let Some(binding) = slot.binding else {
                self.note_unbound(path, slot.gesture, origin);
                continue;
            };
            let at = WriteAt {
                origin,
                gesture: slot.gesture,
                edge: slot.edge.zip(interval.clone()),
                close: close.clone(),
            };
            self.note_write(path, binding, at)?;
        }
        for (child, binding, gesture, _) in column_writes(site) {
            let at = WriteAt {
                origin,
                gesture,
                edge: None,
                close: close.clone(),
            };
            self.note_write(format!("{}/{child}", site.path), &binding, at)?;
        }
        if let (ControlNode::Popover { .. }, Some(BindingRef::View { id, .. })) =
            (site.control, site.read)
        {
            self.popovers
                .entry(id.0.clone())
                .or_default()
                .insert(instance.to_owned());
            self.bind(
                site.path.to_owned(),
                origin,
                Gesture::Press,
                Target::View(id.0.clone(), Write::Flag(ViewSet::Off)),
            )?;
        }
        Ok(())
    }

    pub(crate) fn note_unbound(&mut self, path: String, gesture: Gesture, origin: &SourceUri) {
        self.unbound.insert((path, gesture), origin.clone());
    }

    pub(crate) fn note_write(
        &mut self,
        path: String,
        binding: &BindingRef,
        at: WriteAt,
    ) -> Result<(), UiDocError> {
        let WriteAt {
            gesture,
            origin,
            edge,
            close,
        } = at;
        let target = match binding {
            BindingRef::Command { id, with }
            | BindingRef::Model { id, with }
            | BindingRef::Parameter { id, with } => Target::Endpoint(Declared {
                edge,
                close,
                key: scoped_key(&id.0, with),
            }),
            BindingRef::Telemetry { .. } => return Ok(()),
            BindingRef::View { .. } | BindingRef::Page { .. } => {
                let Some((state, write)) = self.view_target(&path, binding, origin) else {
                    return Ok(());
                };
                self.origin
                    .entry(state.clone())
                    .or_insert_with(|| (origin.clone(), path.clone()));
                Target::View(state, write)
            }
        };
        self.bind(path, origin, gesture, target)
    }

    fn view_target(
        &mut self,
        path: &str,
        binding: &BindingRef,
        origin: &SourceUri,
    ) -> Option<(String, Write)> {
        match binding {
            BindingRef::View { id, set, .. } => Some((id.0.clone(), Write::Flag(*set))),
            BindingRef::Page {
                id,
                name: Some(name),
            } => {
                self.named.push(Named {
                    origin: origin.clone(),
                    page: name.clone(),
                    path: path.to_owned(),
                    state: id.0.clone(),
                });
                Some((id.0.clone(), Write::Page(name.clone())))
            }
            BindingRef::Page { name: None, .. }
            | BindingRef::Command { .. }
            | BindingRef::Model { .. }
            | BindingRef::Parameter { .. }
            | BindingRef::Telemetry { .. } => None,
        }
    }
}

pub(crate) struct WriteAt<'a> {
    pub(crate) gesture: Gesture,
    pub(crate) origin: &'a SourceUri,
    pub(crate) edge: Option<(Edge, String)>,
    pub(crate) close: Option<String>,
}

impl<'a> WriteAt<'a> {
    pub(crate) const fn plain(gesture: Gesture, origin: &'a SourceUri) -> Self {
        Self {
            gesture,
            origin,
            edge: None,
            close: None,
        }
    }
}

fn endpoint_key(binding: &BindingRef) -> Option<String> {
    match binding {
        BindingRef::Command { id, with }
        | BindingRef::Model { id, with }
        | BindingRef::Parameter { id, with }
        | BindingRef::Telemetry { id, with } => Some(scoped_key(&id.0, with)),
        BindingRef::View { .. } | BindingRef::Page { .. } => None,
    }
}

fn unbound_gesture(site: ControlSite<'_>) -> Option<Gesture> {
    if matches!(site.control, ControlNode::Popover { .. }) {
        return (!matches!(site.read, Some(BindingRef::View { .. }))).then_some(Gesture::Press);
    }
    let (gesture, _) = primary(site.control)?;
    match gesture {
        _ if site.write.is_none() => Some(gesture),
        Gesture::Step if site.read.is_none() && site.writes.reset.is_none() => Some(Gesture::Press),
        _ => None,
    }
}
