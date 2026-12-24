use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};

use kithara_app_library::{
    BranchNode, Cause, Context, Environment, Factory, KeyAccess, LibrarySource, PAGES, PageStatus,
    Registration, SECTIONS, Secrets, SourceCapabilities, SourceFault, worded,
};
use kithara_net::{HttpClient, Net};
use kithara_platform::{
    CancelToken,
    sync::Arc,
    time::{Duration, Instant},
    tokio::runtime::Handle,
};
use kithara_ui::{
    error::UiDocError,
    module::IconName,
    render::{ReadValue, TableRow, WriteValue},
    text::TextDoc,
};
use url::Url;

use crate::{
    Account, Client, Config, Error, MediaTrack, Opener, Playlist, SearchScope, TrackId,
    job::Job,
    streaming::Streaming,
    ui::{
        catalogue::Catalogue,
        consts, page,
        request::{Loaded, Request},
        section::{self, Section},
    },
};

pub(super) fn playlists(branch: &mut BranchNode) -> Option<&mut BranchNode> {
    branch
        .children
        .iter_mut()
        .find(|node| node.key == consts::PLAYLISTS)
}

pub(super) fn accept_playlists(branch: &mut BranchNode, listed: Vec<Playlist>) {
    let Some(node) = playlists(branch) else {
        return;
    };
    node.unlisted = false;
    node.count = u32::try_from(listed.len()).ok();
    node.children = listed
        .into_iter()
        .map(|playlist| {
            BranchNode::new(
                &format!("{}{}", consts::PLAYLIST_PREFIX, playlist.id.0),
                playlist.title,
                IconName::Playlist,
            )
        })
        .collect();
}

pub(super) fn unlist_playlists(branch: &mut BranchNode) {
    if let Some(node) = playlists(branch) {
        node.unlisted = true;
        node.count = None;
        node.children.clear();
    }
}

pub struct Source<N> {
    pub(super) branch: BranchNode,
    pub(super) client: Client<N>,
    pub(super) runtime: Handle,
    pub(super) cancel: CancelToken,
    pub(super) catalogue: Catalogue,
    pub(super) load: Load,
    pub(super) suggestions: Option<Job<Result<Vec<String>, Error>>>,
    pub(super) expanded: bool,
    pub(super) listing: Option<Job<Result<Vec<Playlist>, Error>>>,
    pub(super) likes: HashMap<TrackId, Job<Result<bool, Error>>>,
    pub(super) faults: Faults,
    pub(super) account: Account,
    section: Section,
    pub(super) streaming: Streaming,
    pub(super) has_token: bool,
}

pub(super) enum Load {
    Idle,
    Due {
        due: Instant,
        request: Request,
    },
    Running(Job<Result<Loaded, Error>>),
    Enriching {
        ids: Vec<TrackId>,
        job: Job<Result<Vec<MediaTrack>, Error>>,
    },
    EnrichmentFailed(Vec<TrackId>),
}

impl Load {
    pub(super) fn is_loading(&self) -> bool {
        matches!(
            self,
            Self::Due { .. } | Self::Running(_) | Self::Enriching { .. }
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Operation {
    Page,
    Suggestions,
    Playlists,
    Like,
}

struct RecordedFault {
    fault: SourceFault,
    detail: String,
    retry_at: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Faults {
    each: BTreeMap<Operation, RecordedFault>,
    text: String,
}

impl Faults {
    pub(super) fn may_rerun(&self, operation: Operation, now: Instant) -> bool {
        self.each.get(&operation).is_some_and(|recorded| {
            recorded.fault.recoverable() && recorded.retry_at.is_none_or(|due| now >= due)
        })
    }

    pub(super) fn record<T>(
        &mut self,
        operation: Operation,
        result: Result<T, Error>,
    ) -> Option<T> {
        match &result {
            Ok(_) => self.each.remove(&operation),
            Err(error) => {
                let fault = SourceFault::from(error);
                let now = Instant::now();
                let retry_at = match fault {
                    SourceFault::RateLimited {
                        retry_after_secs: Some(secs),
                    } => Some(now + Duration::from_secs(secs.min(consts::MAX_COOLDOWN.as_secs()))),
                    _ => None,
                };
                self.each.insert(
                    operation,
                    RecordedFault {
                        fault,
                        detail: error.to_string(),
                        retry_at,
                    },
                )
            }
        };
        self.text = self
            .each
            .values()
            .map(|recorded| recorded.detail.as_str())
            .collect::<Vec<&str>>()
            .join("; ");
        result.ok()
    }
}

impl<N: Net + Clone + 'static> Source<N> {
    fn signed_out_fault(&self) -> SourceFault {
        match self.section.row.fault {
            Some(crate::account::AccountError::Rejected) => SourceFault::AuthExpired,
            _ => SourceFault::AuthRequired,
        }
    }

    /// # Errors
    /// Returns an error if a source caption is absent from the text document.
    fn new(
        client: Client<N>,
        runtime: Handle,
        cancel: CancelToken,
        mut account: Account,
        text: &TextDoc,
        streaming: Streaming,
    ) -> Result<Self, UiDocError> {
        let mut branch = BranchNode::new(
            consts::ID,
            worded(text, "library.source.zvuk", consts::ID)?,
            IconName::Zvuk,
        );
        branch.children = vec![
            BranchNode::new(
                consts::SEARCH,
                worded(text, "zvuk.node.search", consts::ID)?,
                IconName::Search,
            ),
            BranchNode::new(
                consts::LIKED,
                worded(text, "zvuk.node.liked", consts::ID)?,
                IconName::Heart,
            ),
            BranchNode::new(
                consts::PLAYLISTS,
                worded(text, "zvuk.node.playlists", consts::ID)?,
                IconName::Folder,
            ),
        ];
        unlist_playlists(&mut branch);
        let section = Section::new(text, account.row.borrow_and_update().clone())?;
        let has_token = account.token.borrow().is_some();
        Ok(Self {
            branch,
            client,
            runtime,
            cancel,
            catalogue: Catalogue::default(),
            load: Load::Idle,
            suggestions: None,
            expanded: false,
            listing: None,
            likes: HashMap::new(),
            faults: Faults::default(),
            account,
            section,
            streaming,
            has_token,
        })
    }
}

#[bon::bon]
impl<N: Net + Clone + 'static> Source<N> {
    /// # Errors
    /// Returns an error if a shipped document does not parse.
    #[builder]
    pub fn registered(
        client: Client<N>,
        secrets: Secrets,
        open: Arc<dyn Opener>,
        runtime: &Handle,
        cancel: CancelToken,
        settings_path: Option<PathBuf>,
    ) -> Result<Registration, UiDocError> {
        let catalogue = page::document()?;
        let settings = page::section()?;
        let account = Account::spawn(client.clone(), secrets, open, runtime, cancel.child());
        let grant = KeyAccess::new(
            crate::consts::KEY_DOMAIN,
            crate::consts::AUTH_HEADER,
            account.token.clone(),
        );
        let runtime = runtime.clone();
        let streaming = Streaming::new(&runtime, &cancel, settings_path);
        Ok(Registration::new(page::page(), move |text| {
            Ok(Box::new(Self::new(
                client, runtime, cancel, account, text, streaming,
            )?))
        })
        .fill(PAGES, catalogue)
        .fill(SECTIONS, settings)
        .key_access(grant))
    }
}

impl Source<HttpClient> {
    pub const FACTORY: Factory = Factory {
        id: consts::ID,
        register: Self::register,
    };

    fn register(environment: &Environment, context: Context) -> Result<Registration, Cause> {
        let config: Config = context.section()?;
        let browser = environment.clone();
        let settings_path = context.settings_path().map(PathBuf::from);
        Ok(Self::registered()
            .client(Client::new(environment.net().clone(), &config))
            .secrets(environment.secrets().clone())
            .open(Arc::new(move |url: &Url| browser.open_url(url)))
            .runtime(environment.runtime())
            .maybe_settings_path(settings_path)
            .cancel(context.cancel())
            .call()?)
    }
}

impl<N: Net + Clone + 'static> LibrarySource for Source<N> {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            can_search: true,
            has_account: true,
            supports_quality: true,
            ..SourceCapabilities::default()
        }
    }

    fn branch(&self) -> &BranchNode {
        &self.branch
    }

    fn expand(&mut self, node: &str) {
        if node == consts::PLAYLISTS {
            self.expanded = true;
            self.list_playlists();
        }
    }

    fn id(&self) -> &str {
        consts::ID
    }

    fn fault(&self) -> Option<SourceFault> {
        if !self.has_token {
            return Some(self.signed_out_fault());
        }
        self.faults
            .each
            .values()
            .next()
            .map(|recorded| recorded.fault)
    }

    fn resolve_stream(
        &self,
        item_id: &str,
        quality: Option<&str>,
    ) -> Result<kithara_app_library::ResolvedStream, SourceFault> {
        let Some(exposed) = self
            .account
            .token
            .borrow()
            .as_ref()
            .map(|token| token.expose().to_owned())
        else {
            return Err(self.signed_out_fault());
        };
        let mut auth = kithara_net::Headers::default();
        auth.insert(crate::consts::AUTH_HEADER, exposed);
        let mut resolved = self.catalogue.resolve_stream(item_id, quality)?;
        resolved.cache_scope = auth.sensitive_fingerprint();
        Ok(resolved)
    }

    fn read(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        match endpoint {
            "fault_hidden" => Some(ReadValue::Bool(self.faults.each.is_empty())),
            "fault" => Some(ReadValue::Text(&self.faults.text)),
            _ => self
                .streaming
                .read(endpoint)
                .or_else(|| self.section.read(endpoint))
                .or_else(|| self.catalogue.read(endpoint)),
        }
    }

    fn select(&mut self, node: &str) {
        let Some(changed) = self.catalogue.select(node) else {
            return;
        };
        if changed {
            self.suggestions = None;
            self.faults.record(Operation::Page, Ok(()));
            self.queue(Instant::now());
        } else if !self.load.is_loading() && self.faults.may_rerun(Operation::Page, Instant::now())
        {
            self.retry_page();
        }
    }

    fn status(&self) -> PageStatus {
        if !self.has_token {
            PageStatus::Fault(self.signed_out_fault())
        } else if !self.streaming.loaded() || self.load.is_loading() {
            PageStatus::Loading
        } else if !self.catalogue.is_empty() {
            PageStatus::Ready
        } else if let Some(recorded) = self.faults.each.get(&Operation::Page) {
            PageStatus::Fault(recorded.fault)
        } else {
            PageStatus::Empty
        }
    }

    fn tick(&mut self) {
        let previous = self.streaming.adaptive;
        self.streaming.tick();
        if self.streaming.adaptive != previous {
            self.catalogue.set_adaptive(self.streaming.adaptive);
        }
        if matches!(self.account.row.has_changed(), Ok(true)) {
            self.section.row = self.account.row.borrow_and_update().clone();
        }
        if matches!(self.account.token.has_changed(), Ok(true)) {
            self.has_token = self.account.token.borrow_and_update().is_some();
            self.reconnect();
        }
        self.settle();
        self.start();
    }

    fn write(&mut self, endpoint: &str, value: &WriteValue) {
        match (endpoint, value) {
            ("adaptive_streaming", WriteValue::Trigger) => {
                self.streaming
                    .set(!self.streaming.adaptive, &self.runtime, &self.cancel);
                self.catalogue.set_adaptive(self.streaming.adaptive);
            }
            ("query", WriteValue::Text(query)) => {
                if self.catalogue.search(query) {
                    self.suggestions = None;
                    self.queue(Instant::now() + Duration::from_millis(consts::DEBOUNCE_MS));
                    self.start_suggestions();
                }
            }
            ("scope_tracks", WriteValue::Trigger) => self.change_scope(SearchScope::Tracks),
            ("scope_artists", WriteValue::Trigger) => self.change_scope(SearchScope::Artists),
            ("scope_albums", WriteValue::Trigger) => self.change_scope(SearchScope::Albums),
            ("suggestion_0", WriteValue::Trigger) => self.choose_suggestion(0),
            ("suggestion_1", WriteValue::Trigger) => self.choose_suggestion(1),
            ("suggestion_2", WriteValue::Trigger) => self.choose_suggestion(2),
            ("open_entity", WriteValue::Text(action)) => self.open_entity(action),
            ("back", WriteValue::Trigger) => self.back(),
            ("load_more", WriteValue::Trigger) => self.load_more(),
            ("like_track", WriteValue::Text(id)) => self.like(id),
            (endpoint, WriteValue::Trigger) => {
                if let Some(command) = section::command(endpoint) {
                    let _ = self.account.commands.send(command);
                }
            }
            _ => {}
        }
    }

    delegate::delegate! {
        to self.catalogue {
            fn analysis_key(&self, row: usize) -> Option<&str>;
            fn rows(&self, selected: Option<&str>) -> Vec<TableRow<'_>>;
            fn row_key(&self, row: usize) -> Option<&str>;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn huge_retry_after_caps_cooldown_without_panicking() {
        let mut faults = Faults::default();
        let error = Error::Status {
            status: NonZeroU16::new(429).expect("429 is nonzero"),
            retry_after_secs: Some(u64::MAX),
        };
        faults.record::<()>(Operation::Page, Err(error));
        let now = Instant::now();
        assert_eq!(
            faults.each.get(&Operation::Page).map(|entry| entry.fault),
            Some(SourceFault::RateLimited {
                retry_after_secs: Some(u64::MAX),
            })
        );
        assert!(!faults.may_rerun(Operation::Page, now));
        assert!(faults.may_rerun(Operation::Page, now + consts::MAX_COOLDOWN));
    }
}
