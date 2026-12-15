use std::ops::{Add, AddAssign};

/// Reuse counters for one physical pool slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolStats {
    /// Acquisitions that created a fresh empty buffer.
    pub alloc_misses: u64,
    /// Acquisitions served by the caller thread's shard.
    pub home_hits: u64,
    /// Returned buffers rejected by their shard.
    pub put_drops: u64,
    /// Acquisitions served by a different thread shard.
    pub steal_hits: u64,
}

impl PoolStats {
    /// Sums two counter sets field-wise without wrapping.
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            alloc_misses: self.alloc_misses.saturating_add(other.alloc_misses),
            home_hits: self.home_hits.saturating_add(other.home_hits),
            put_drops: self.put_drops.saturating_add(other.put_drops),
            steal_hits: self.steal_hits.saturating_add(other.steal_hits),
        }
    }
}

impl Add for PoolStats {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

impl AddAssign for PoolStats {
    fn add_assign(&mut self, other: Self) {
        *self = self.saturating_add(other);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::PoolStats;

    #[kithara::test]
    fn saturating_add_sums_all_fields() {
        let left = PoolStats {
            alloc_misses: 1,
            home_hits: 2,
            put_drops: 3,
            steal_hits: 4,
        };
        let right = PoolStats {
            alloc_misses: 10,
            home_hits: 20,
            put_drops: 30,
            steal_hits: 40,
        };
        let sum = left.saturating_add(right);
        assert_eq!(sum.alloc_misses, 11);
        assert_eq!(sum.home_hits, 22);
        assert_eq!(sum.put_drops, 33);
        assert_eq!(sum.steal_hits, 44);
        assert_eq!(left + right, sum);
    }
}
