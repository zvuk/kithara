use kithara_ui::{
    error::UiDocError,
    ids::SourceUri,
    module::IconName,
    render::{ReadValue, TableRow, WriteValue},
    text::TextDoc,
};

use crate::{DirectStream, ResolvedStream, SourceCapabilities, SourceFault, StreamAccess};

/// Library page collection and origin for source caption errors.
pub const PAGES: &str = "app-library/pages";

/// Settings window collection a source fills with its section.
pub const SECTIONS: &str = "app-settings/sections";

/// One branch of the library tree and the page its nodes show.
pub trait LibrarySource {
    /// The playable source of a listed row in the queue's canonical form,
    /// which the shell keys analysis by.
    fn analysis_key(&self, row: usize) -> Option<&str>;

    fn branch(&self) -> &BranchNode;

    fn capabilities(&self) -> SourceCapabilities;

    /// The current operation failure, including failures alongside visible rows.
    fn fault(&self) -> Option<SourceFault> {
        match self.status() {
            PageStatus::Fault(fault) => Some(fault),
            _ => None,
        }
    }

    fn stream_access(&self) -> StreamAccess {
        StreamAccess::Url
    }

    /// Resolves request data without opening a second transfer pipeline.
    ///
    /// # Errors
    /// Returns the typed resolution failure, never a request to try direct access.
    fn resolve_stream(
        &self,
        _item_id: &str,
        _quality: Option<&str>,
    ) -> Result<ResolvedStream, SourceFault> {
        Err(SourceFault::Unsupported("resolve_stream"))
    }

    /// Opens bytes only for a source declaring direct access.
    ///
    /// # Errors
    /// Returns the provider's typed refusal or unsupported operation by default.
    fn open_stream(&self, _item_id: &str) -> Result<DirectStream, SourceFault> {
        Err(SourceFault::Unsupported("open_stream"))
    }

    fn expand(&mut self, node: &str);

    fn id(&self) -> &str;

    /// A read its page declares, by the endpoint's name under `source.`.
    fn read(&self, _endpoint: &str) -> Option<ReadValue<'_>> {
        None
    }

    fn row_key(&self, row: usize) -> Option<&str>;

    fn rows(&self, selected: Option<&str>) -> Vec<TableRow<'_>>;

    fn select(&mut self, node: &str);

    fn status(&self) -> PageStatus;

    fn tick(&mut self);

    /// A write its page declares, by the endpoint's name under `source.`,
    /// delivered to this source alone.
    fn write(&mut self, _endpoint: &str, _value: &WriteValue) {}
}

/// Where a source's page stands; the shell words its typed state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageStatus {
    /// It lists at least one row.
    Ready,
    Loading,
    /// It has no row to list.
    Empty,
    Fault(SourceFault),
}

/// One node of a source's branch.
pub struct BranchNode {
    /// Names the node to its source; unique within the branch.
    pub key: String,
    pub label: String,
    pub icon: IconName,
    pub count: Option<u32>,
    pub children: Vec<Self>,
    /// Its children are not known yet; it opens all the same.
    pub unlisted: bool,
    /// Selecting it shows a page of its own. A node with children and no page
    /// opens and closes on a press of its whole row.
    pub page: bool,
}

impl BranchNode {
    #[must_use]
    pub fn new(key: &str, label: String, icon: IconName) -> Self {
        Self {
            label,
            icon,
            key: key.to_owned(),
            count: None,
            children: Vec::new(),
            unlisted: false,
            page: false,
        }
    }
}

/// The catalog's words for a source's fixed label.
///
/// # Errors
/// Returns [`UiDocError::UnknownTextKey`] when the catalog does not word `key`.
pub fn worded(text: &TextDoc, key: &str, path: &str) -> Result<String, UiDocError> {
    text.get(key)
        .map(str::to_owned)
        .ok_or_else(|| UiDocError::UnknownTextKey {
            origin: SourceUri(PAGES.to_owned()),
            key: key.to_owned(),
            path: path.to_owned(),
        })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{PlaylistOps, RadioSeeds, RefusalReason};

    struct Streams {
        branch: BranchNode,
        access: StreamAccess,
    }

    impl LibrarySource for Streams {
        fn analysis_key(&self, _row: usize) -> Option<&str> {
            None
        }

        fn branch(&self) -> &BranchNode {
            &self.branch
        }

        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::default()
        }

        fn expand(&mut self, _node: &str) {}

        fn id(&self) -> &str {
            "synthetic"
        }

        fn row_key(&self, _row: usize) -> Option<&str> {
            None
        }

        fn rows(&self, _selected: Option<&str>) -> Vec<TableRow<'_>> {
            Vec::new()
        }

        fn select(&mut self, _node: &str) {}

        fn status(&self) -> PageStatus {
            PageStatus::Fault(SourceFault::AuthExpired)
        }

        fn tick(&mut self) {}

        fn stream_access(&self) -> StreamAccess {
            self.access
        }

        fn resolve_stream(
            &self,
            _item_id: &str,
            _quality: Option<&str>,
        ) -> Result<ResolvedStream, SourceFault> {
            Err(SourceFault::AuthExpired)
        }

        fn open_stream(&self, _item_id: &str) -> Result<DirectStream, SourceFault> {
            assert_eq!(
                self.access,
                StreamAccess::Direct,
                "URL errors must not open direct bytes"
            );
            Ok(Box::new(std::io::Cursor::new(b"audio")))
        }
    }

    #[kithara::test]
    fn url_failure_and_direct_open_are_independent_contracts() {
        let source = Streams {
            branch: BranchNode::new("synthetic", "Test".to_owned(), IconName::Folder),
            access: StreamAccess::Url,
        };
        assert_eq!(source.stream_access(), StreamAccess::Url);
        assert_eq!(
            source.resolve_stream("track", None),
            Err(SourceFault::AuthExpired)
        );
        assert_eq!(source.fault(), Some(SourceFault::AuthExpired));
        let direct = Streams {
            access: StreamAccess::Direct,
            ..source
        };
        let mut bytes = direct
            .open_stream("track")
            .expect("direct provider opens bytes");
        let mut read = String::new();
        bytes
            .read_to_string(&mut read)
            .expect("direct bytes are readable");
        assert_eq!(read, "audio");
        assert_eq!(
            direct.resolve_stream("track", None),
            Err(SourceFault::AuthExpired)
        );
    }

    #[kithara::test]
    fn capability_matrices_preserve_independent_actions() {
        let capabilities = SourceCapabilities {
            playlist_ops: PlaylistOps::AddRemove,
            radio_seeds: RadioSeeds {
                track: true,
                ..RadioSeeds::default()
            },
            ..SourceCapabilities::default()
        };
        assert!(capabilities.playlist_ops.can_modify());
        assert!(!capabilities.playlist_ops.can_reorder());
        assert!(PlaylistOps::Reorder.can_modify());
        assert!(PlaylistOps::Reorder.can_reorder());
        assert!(!PlaylistOps::None.can_modify());
        assert!(capabilities.radio_seeds.track);
        assert!(!capabilities.radio_seeds.playlist);
        assert!(!capabilities.radio_seeds.search);
        assert!(!capabilities.radio_seeds.album);
        assert!(!capabilities.radio_seeds.artist);
    }

    #[kithara::test]
    fn recovery_uses_fault_categories_and_preserves_cooldown() {
        let fault = SourceFault::RateLimited {
            retry_after_secs: Some(31),
        };
        assert_eq!(fault.kind(), "rate_limited");
        assert!(fault.recoverable());
        assert!(SourceFault::Connectivity.recoverable());
        assert!(!SourceFault::AuthExpired.recoverable());
        assert_ne!(
            SourceFault::Refused(RefusalReason::Network),
            SourceFault::Connectivity
        );
    }
}
