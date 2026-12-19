use kithara_assets::ResourceKey;
use kithara_bufpool::HasPool;
use kithara_test_utils::kithara;

use crate::variant::HlsVariant;

impl<S> HlsVariant<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Returns evicted `seg_idx` (`-1` for init), or `None` if `key` does not belong to this variant.
    /// Cached bytes return to `Missing`, through the claim if a fetch is in flight; an
    /// unpublished slot keeps waiting for its playlist. Queue reseeding is the caller's job
    /// (see `HlsCoord::broadcast_eviction` for resident reader sessions; variants
    /// without a reader are rebuilt lazily on the next ABR flip).
    #[kithara::probe(variant = self.variant as u64)]
    pub(crate) fn on_evict(&self, key: &ResourceKey) -> Option<i32> {
        self.resources.release(key);
        if let Some(init) = self.resources.init.as_ref()
            && init.resource_id() == key
        {
            init.state().mark_evicted();
            return Some(-1);
        }
        let catalogue = self.segments();
        let (seg_idx, seg) = catalogue
            .entries()
            .find(|(_, seg)| seg.resource_id() == key)?;
        seg.state().mark_evicted();
        i32::try_from(seg_idx).ok()
    }
}
