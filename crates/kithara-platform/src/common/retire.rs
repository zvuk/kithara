#![forbid(unsafe_code)]

use crate::sync::Arc;

/// Values a writer displaced from an `ArcSwap`, held until quiesced.
///
/// A swap pays every reader debt on the displaced value before returning.
/// Once this list is its sole owner, no reader guard can resolve to it.
/// Holding displaced values here makes each guard drop a pure decrement.
/// Frees run only in [`retire`](Self::retire) or [`collect`](Self::collect)
/// under the writer's `&mut` borrow.
#[derive_where::derive_where(Default)]
pub struct Retired<T> {
    displaced: Vec<Arc<T>>,
}

impl<T> Retired<T> {
    /// Free quiesced values without displacing another one.
    pub fn collect(&mut self) {
        self.displaced.retain(|value| Arc::strong_count(value) > 1);
    }

    /// Borrow retained values for off-RT payload accounting.
    #[must_use]
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.displaced.iter().map(|value| &**value)
    }

    /// Free every quiesced value, then hold `displaced` until a later call
    /// finds it quiesced.
    pub fn retire(&mut self, displaced: Arc<T>) {
        self.collect();
        self.displaced.push(displaced);
    }
}

#[cfg(test)]
mod tests {
    use arc_swap::ArcSwap;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::sync::Weak;

    /// A reader guard held across retires is never the last owner of displaced
    /// values. Dropping it leaves the value on the list, and the next retire
    /// frees it.
    #[kithara::test]
    fn displaced_value_is_freed_by_the_writer() {
        let published = ArcSwap::from_pointee(0_u8);
        let mut retired = Retired::default();
        let reader = published.load();
        let displaced: Weak<u8> = Arc::downgrade(&reader);

        retired.retire(published.swap(Arc::new(1)));
        retired.retire(published.swap(Arc::new(2)));
        drop(reader);
        assert!(
            displaced.upgrade().is_some(),
            "a reader guard drop never frees a displaced value"
        );

        retired.retire(published.swap(Arc::new(3)));
        assert!(
            displaced.upgrade().is_none(),
            "the next retire frees a quiesced value"
        );
    }

    #[kithara::test]
    fn collection_frees_only_quiesced_values() {
        let mut retired = Retired::default();
        let held = Arc::new(2_u8);
        let held_weak = Arc::downgrade(&held);
        let reader = Arc::clone(&held);
        retired.retire(held);
        let quiesced = Arc::new(1_u8);
        let quiesced_weak = Arc::downgrade(&quiesced);
        retired.retire(quiesced);

        retired.collect();
        assert!(quiesced_weak.upgrade().is_none());
        assert!(held_weak.upgrade().is_some());
        drop(reader);
        assert!(held_weak.upgrade().is_some());
        retired.collect();
        assert!(held_weak.upgrade().is_none());
    }
}
