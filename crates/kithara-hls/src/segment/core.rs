use std::ops::Range;

use kithara_assets::{AssetScope, ResourceKey};
use kithara_bufpool::HasPool;
use kithara_drm::DecryptContext;
use kithara_platform::{sync::Arc, time::Duration};
use url::Url;

use crate::{
    handle::ResourceHandle,
    segment::{SegmentSize, SegmentSlotState},
};

/// Decryption disposition for a segment / init resource. Replaces
/// `decrypt_ctx: Option<DecryptContext>`, whose `.is_some()` /
/// `.map_or_else` discrimination on the acquire path conflated "no key"
/// with "cleartext". `Plain` is the explicit cleartext case; `Encrypted`
/// carries the AES-128 [`DecryptContext`].
#[derive(Debug, Clone)]
pub(crate) enum SegmentContent {
    Plain,
    Encrypted(DecryptContext),
}

impl From<Option<DecryptContext>> for SegmentContent {
    fn from(ctx: Option<DecryptContext>) -> Self {
        ctx.map_or(Self::Plain, Self::Encrypted)
    }
}

/// An init prefix or media segment cache slot in the variant's content domain.
/// Common queries delegate to the arm; decode time and duration belong to [`MediaSegment`].
/// Reads use [`VariantSegments`](crate::variant::VariantSegments) to retain the scoped resource handle.
#[derive(Debug)]
pub(crate) enum Segment {
    Init(InitSegment),
    Media(MediaSegment),
}

impl Segment {
    /// The media arm, or `None` for the init slot — the seam for the
    /// media-only `decode_time` / `duration` accessors. `segments()` only ever
    /// holds `Media` arms, so callers iterating it always get `Some`.
    pub(crate) const fn as_media(&self) -> Option<&MediaSegment> {
        match self {
            Self::Init(_) => None,
            Self::Media(s) => Some(s),
        }
    }

    /// Whether every byte in `range` is already present on disk for this slot.
    pub(crate) fn contains<S>(&self, scope: &AssetScope<S>, range: Range<u64>) -> bool
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        self.resource(scope).contains(range)
    }

    /// Decryption disposition — the acquire path branches on it.
    pub(crate) const fn content(&self) -> &SegmentContent {
        match self {
            Self::Init(s) => &s.content,
            Self::Media(s) => &s.content,
        }
    }

    /// Independent acquisition state over the same immutable asset identity.
    pub(crate) fn reader_projection(&self) -> Self {
        let size = if self.size().is_exact() {
            SegmentSize::seed(self.read_len())
        } else {
            SegmentSize::placeholder(self.len())
        };
        match self {
            Self::Init(segment) => Self::Init(InitSegment {
                state: SegmentSlotState::missing(),
                resource_id: segment.resource_id.clone(),
                content: segment.content.clone(),
                size,
                url: segment.url.clone(),
            }),
            Self::Media(segment) => Self::Media(MediaSegment {
                state: SegmentSlotState::missing(),
                resource_id: segment.resource_id.clone(),
                content: segment.content.clone(),
                size,
                url: segment.url.clone(),
                decode_time: segment.decode_time,
                duration: segment.duration,
            }),
        }
    }

    pub(crate) const fn resource<'a, S>(&'a self, scope: &'a AssetScope<S>) -> ResourceHandle<'a, S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        ResourceHandle::new(scope, self.resource_id(), self.url())
    }

    /// The segment's resource key.
    pub(crate) const fn resource_id(&self) -> &ResourceKey {
        match self {
            Self::Init(s) => &s.resource_id,
            Self::Media(s) => &s.resource_id,
        }
    }

    /// The segment's byte-length atom (seed or committed). `len()` reads it.
    pub(crate) const fn size(&self) -> &SegmentSize {
        match self {
            Self::Init(s) => &s.size,
            Self::Media(s) => &s.size,
        }
    }

    /// Cache state. Shared with the slot's `FetchSlot` handle (see
    /// [`MediaSegment::state`]).
    pub(crate) const fn state(&self) -> &Arc<SegmentSlotState> {
        match self {
            Self::Init(s) => &s.state,
            Self::Media(s) => &s.state,
        }
    }

    /// The segment's fetch URL.
    pub(crate) const fn url(&self) -> &Url {
        match self {
            Self::Init(s) => &s.url,
            Self::Media(s) => &s.url,
        }
    }

    delegate::delegate! {
        to self {
            /// Route byte length: `size().get()`. The route length is stable virtual
            /// geometry; the completeness gate is `size().is_exact()`.
            #[expr($.get())]
            #[call(size)]
            pub(crate) fn len(&self) -> u64;
            /// Read byte length: exact committed/probed length when known, otherwise
            /// the route length so descriptors remain addressable before commit.
            #[expr($.read_len())]
            #[call(size)]
            pub(crate) fn read_len(&self) -> u64;
        }
    }
}

#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct MediaSegment {
    /// Cache state. The owning [`FetchClaim<Downloading>`](crate::segment::FetchClaim) handle (held by the
    /// segment's `FetchSlot`) shares this `Arc` and flips it on settle:
    /// `Loaded` on success, `Missing` on recoverable failure. Stale
    /// settles (cancelled before completion) are gated by
    /// `FetchSlot.cancel` and leave the slot untouched.
    pub(crate) state: Arc<SegmentSlotState>,
    #[field(get, vis = "pub(crate)", copy)]
    pub(crate) decode_time: Duration,
    #[field(get, vis = "pub(crate)", copy)]
    pub(crate) duration: Duration,
    pub(crate) resource_id: ResourceKey,
    pub(crate) content: SegmentContent,
    /// Media size state. Non-exact placeholders are routeable before commit;
    /// committed lengths update the contiguous HLS byte map.
    pub(crate) size: SegmentSize,
    pub(crate) url: Url,
}

#[derive(Debug)]
pub(crate) struct InitSegment {
    /// Shared with the init segment's `FetchSlot` handle; see
    /// [`MediaSegment::state`].
    pub(crate) state: Arc<SegmentSlotState>,
    pub(crate) resource_id: ResourceKey,
    /// Decryption disposition for the init segment. HLS init segments
    /// don't carry their own `#EXT-X-KEY`; an encrypted variant mirrors
    /// the first media segment's key — the standard packaging convention.
    pub(crate) content: SegmentContent,
    /// Init size state — see [`MediaSegment::size`].
    pub(crate) size: SegmentSize,
    pub(crate) url: Url,
}
