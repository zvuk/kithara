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

/// Decryption disposition for a segment or init resource.
/// Replaces `decrypt_ctx: Option<DecryptContext>`, whose `.is_some()` checks conflated "no key" with "cleartext".
/// `Plain` means cleartext; `Encrypted` carries the AES-128 [`DecryptContext`].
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

#[derive(Debug)]
pub(crate) enum Segment {
    Init(InitSegment),
    Media(MediaSegment),
}

impl Segment {
    pub(crate) const fn as_media(&self) -> Option<&MediaSegment> {
        match self {
            Self::Init(_) => None,
            Self::Media(s) => Some(s),
        }
    }

    pub(crate) fn contains<S>(&self, scope: &AssetScope<S>, range: Range<u64>) -> bool
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        self.resource(scope).contains(range)
    }

    pub(crate) const fn content(&self) -> &SegmentContent {
        match self {
            Self::Init(s) => &s.content,
            Self::Media(s) => &s.content,
        }
    }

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

    pub(crate) const fn resource_id(&self) -> &ResourceKey {
        match self {
            Self::Init(s) => &s.resource_id,
            Self::Media(s) => &s.resource_id,
        }
    }

    pub(crate) const fn size(&self) -> &SegmentSize {
        match self {
            Self::Init(s) => &s.size,
            Self::Media(s) => &s.size,
        }
    }

    pub(crate) const fn state(&self) -> &Arc<SegmentSlotState> {
        match self {
            Self::Init(s) => &s.state,
            Self::Media(s) => &s.state,
        }
    }

    pub(crate) const fn url(&self) -> &Url {
        match self {
            Self::Init(s) => &s.url,
            Self::Media(s) => &s.url,
        }
    }

    delegate::delegate! {
        to self {
            #[expr($.get())]
            #[call(size)]
            pub(crate) fn len(&self) -> u64;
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
    pub(crate) size: SegmentSize,
    pub(crate) url: Url,
}

#[derive(Debug)]
pub(crate) struct InitSegment {
    pub(crate) state: Arc<SegmentSlotState>,
    pub(crate) resource_id: ResourceKey,
    pub(crate) content: SegmentContent,
    pub(crate) size: SegmentSize,
    pub(crate) url: Url,
}
