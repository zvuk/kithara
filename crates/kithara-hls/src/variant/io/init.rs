use std::ops::Range;

use kithara_assets::AssetResource;
#[cfg(test)]
use kithara_assets::ResourceKey;
use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_net::NetError;
use kithara_stream::{StreamResult, needs_exact_byte_sizes};

use crate::{
    HlsResult, consts,
    playlist::PlaylistState,
    segment::{InitSegment, PlannedFetch, Segment, SegmentContent, SegmentSize, SegmentSlotState},
    variant::{HlsVariant, PlanCtx},
};

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Builds the variant's init slot.
    /// `Some(Segment::Init)` exists iff the playlist carries an `#EXT-X-MAP` URL, regardless of known byte length (R5).
    /// An unsized init still leaves `init_size() == 0` until its committed `final_len` arrives.
    /// Keying on size drops it, causing `read_at(0)` to serve segment 0 or stall.
    /// `None` means no `#EXT-X-MAP`, or a byte-range init inside segment 0.
    pub(in crate::variant) fn build_init_entry(
        playlist_state: &PlaylistState,
        variant_idx: usize,
        decrypt_ctx: Option<DecryptContext>,
        ctx: &PlanCtx<S>,
    ) -> HlsResult<Option<Segment>> {
        let Some(url) = playlist_state.init_url(variant_idx) else {
            return Ok(None);
        };
        let needs_exact = needs_exact_byte_sizes(
            playlist_state.variant_codec(variant_idx),
            playlist_state.variant_container(variant_idx),
        );
        let size = if !needs_exact {
            SegmentSize::placeholder(consts::INIT_PLACEHOLDER_BYTES)
        } else {
            SegmentSize::default()
        };
        Ok(Some(Segment::Init(InitSegment {
            resource_id: ctx.scope.key(&AssetResource::Url(url.clone()))?,
            url,
            state: SegmentSlotState::missing(),
            size,
            content: SegmentContent::from(decrypt_ctx),
        })))
    }

    /// Committed on-disk length of the (separately fetched) init segment, as
    /// [`committed_final_len`](Self::committed_final_len) for media.
    pub(in crate::variant) fn init_committed_final_len(&self) -> Option<u64> {
        self.resources
            .init
            .as_ref()?
            .committed_len(&self.resources.scope)
    }

    /// Whether every byte in `range` is present on disk for the init segment.
    pub(in crate::variant) fn init_contains(&self, range: Range<u64>) -> bool {
        self.resources
            .init
            .as_ref()
            .is_some_and(|seg| seg.size().is_exact() && seg.contains(&self.resources.scope, range))
    }

    pub(in crate::variant) fn init_downloading(&self) -> bool {
        self.resources
            .init
            .as_ref()
            .is_some_and(|seg| seg.state().is_downloading())
    }

    /// Whether the declared init settled terminally (`Failed`).
    pub(crate) fn init_failed(&self) -> bool {
        self.resources
            .init
            .as_ref()
            .is_some_and(|seg| seg.state().is_failed())
    }

    /// The typed fetch cause the declared init settled with, when it failed on
    /// one.
    pub(crate) fn init_fetch_cause(&self) -> Option<NetError> {
        self.resources
            .init
            .as_ref()
            .and_then(|seg| seg.state().failure_cause().cloned())
    }

    /// A declared unsized init reserves the addressable prefix even after a terminal failure.
    pub(in crate::variant) fn init_prefix_is_unsized(&self) -> bool {
        self.has_init() && self.init_size() == 0 && self.header_is_addressable()
    }

    /// Read `range` of the init segment into `dst` through the [`Segment`]
    /// cascade. `Ok(None)` when there is no init or its bytes are not on disk
    /// yet.
    pub(in crate::variant) fn init_read_at(
        &self,
        range: Range<u64>,
        dst: &mut [u8],
    ) -> StreamResult<Option<usize>> {
        self.resources.init.as_ref().map_or_else(
            || Ok(None),
            |seg| {
                if !seg.size().is_exact() {
                    return Ok(None);
                }
                let vouched = range.start < range.end
                    && seg.contains(&self.resources.scope, range.start..range.start + 1);
                let read = self.resources.read_at(seg, range, dst)?;
                if read.is_none() && vouched {
                    self.requeue_lost(PlannedFetch::Init);
                }
                Ok(read)
            },
        )
    }

    /// Resource key for the variant's init segment -`None` when the
    /// playlist has no `#EXT-X-MAP` (raw TS/AAC). Test-only assertion helper;
    /// the reader paths read the init through its segment resource.
    #[cfg(test)]
    pub(crate) fn init_resource(&self) -> Option<ResourceKey> {
        Some(self.resources.init.as_ref()?.resource_id().clone())
    }

    /// Whether the next dispatch must issue the separate init fetch (CMAF `EXT-X-MAP`).
    /// True only if the variant has a non-zero unloaded init segment.
    pub(in crate::variant) fn needs_init_fetch(&self) -> bool {
        self.resources
            .init
            .as_ref()
            .is_some_and(|seg| !seg.state().is_loaded())
    }

    delegate::delegate! {
        to self.resources.init {
            /// Whether this variant declares a separately fetched `#EXT-X-MAP` init,
            /// regardless of whether its size is yet known.
            #[call(is_some)]
            pub(crate) const fn has_init(&self) -> bool;
            /// Borrow the init slot - the fetch path matches on it, reading the init
            /// `Segment`'s `url` / `content` / `resource_id` and claiming its state
            /// atom. `None` for a variant with no separate init.
            #[call(as_ref)]
            pub(in crate::variant) const fn init(&self) -> Option<&Segment>;
            #[expr($.map_or(0, Segment::len))]
            #[call(as_ref)]
            pub(in crate::variant) fn init_route_size(&self) -> u64;
            #[expr($.map_or(0, Segment::read_len))]
            #[call(as_ref)]
            pub(crate) fn init_size(&self) -> u64;
        }
    }
}
