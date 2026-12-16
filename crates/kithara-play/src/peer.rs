use kithara_abr::Abr;
use kithara_download::Peer;
use kithara_platform::CancelToken;

/// A non-adaptive fetch peer tied to its owner's cancellation token.
pub(crate) struct FetchPeer {
    pub(crate) cancel: CancelToken,
}

impl Abr for FetchPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for FetchPeer {}
