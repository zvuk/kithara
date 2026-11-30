use super::{counting::Counters, excluded::ExcludedSet};

#[test]
fn insert_and_remove_tracks_present_and_missing_addresses() {
    let mut set = ExcludedSet::new();
    assert!(!set.insert(ExcludedSet::EMPTY));
    assert!(!set.remove(0x1000));

    assert!(set.insert(0x1000));
    assert!(set.insert(0x1000));
    assert_eq!(set.len, 1);

    assert!(set.insert(0x2000));
    assert_eq!(set.len, 2);

    assert!(set.remove(0x1000));
    assert!(!set.remove(0x1000));
    assert_eq!(set.len, 1);

    assert!(set.remove(0x2000));
    assert_eq!(set.len, 0);
}

#[test]
fn backward_shift_deletion_preserves_wrap_around_probe_chains() {
    let mut set = ExcludedSet::new();
    let mask = set.cap - 1;
    let target_slot = set.cap - 1;

    let mut colliding = Vec::new();
    let mut candidate = 0x1000usize;
    while colliding.len() < 5 {
        if ExcludedSet::hash_slot(candidate, mask) == target_slot {
            colliding.push(candidate);
        }
        candidate += 0x100;
    }

    for &addr in &colliding {
        assert!(set.insert(addr));
    }
    assert_eq!(set.len, colliding.len());

    assert!(set.remove(colliding[0]));
    assert!(set.remove(colliding[2]));
    assert_eq!(set.len, 3);

    assert!(set.remove(colliding[4]));
    assert!(set.remove(colliding[1]));
    assert!(set.remove(colliding[3]));
    assert_eq!(set.len, 0);
}

#[test]
fn set_grows_past_inline_capacity_and_releases_heap_when_empty() {
    let mut set = ExcludedSet::new();
    let count = 600usize;

    for i in 1..=count {
        let addr = i * 64;
        assert!(set.insert(addr));
    }
    assert_eq!(set.len, count);
    assert!(!set.heap_ptr.is_null());
    assert!(set.cap > ExcludedSet::INLINE_CAP);

    for i in 1..=count {
        let addr = i * 64;
        assert!(set.remove(addr));
    }
    assert_eq!(set.len, 0);
    assert!(set.heap_ptr.is_null());
    assert_eq!(set.cap, ExcludedSet::INLINE_CAP);
}

#[test]
fn bootstrap_changes_do_not_perturb_worker_balance() {
    let counters = Counters::new();

    counters.process.charge(512);
    assert_eq!(counters.active(true).live_bytes(), 512);
    assert_eq!(counters.active(false).live_bytes(), 0);

    counters.process.resize(512, 900);
    assert_eq!(counters.active(true).live_bytes(), 900);
    assert_eq!(counters.active(true).peak_bytes(), 900);
    assert_eq!(counters.active(false).live_bytes(), 0);
    assert_eq!(counters.active(false).peak_bytes(), 0);

    counters.process.release(900);
    assert_eq!(counters.active(true).live_bytes(), 0);
    assert_eq!(counters.active(true).peak_bytes(), 900);
    assert_eq!(counters.active(false).live_bytes(), 0);
    assert_eq!(counters.active(false).peak_bytes(), 0);
}

#[test]
fn worker_allocations_update_both_balances_with_independent_peaks() {
    let counters = Counters::new();

    counters.process.charge(300);
    counters.charge_all(1_000);
    assert_eq!(counters.active(true).live_bytes(), 1_300);
    assert_eq!(counters.active(false).live_bytes(), 1_000);
    assert_eq!(counters.active(false).peak_bytes(), 1_000);

    counters.resize_all(1_000, 1_500);
    assert_eq!(counters.active(true).live_bytes(), 1_800);
    assert_eq!(counters.active(false).live_bytes(), 1_500);
    assert_eq!(counters.active(false).peak_bytes(), 1_500);

    counters.release_all(500);
    assert_eq!(counters.active(true).live_bytes(), 1_300);
    assert_eq!(counters.active(false).live_bytes(), 1_000);
    assert_eq!(counters.active(true).peak_bytes(), 1_800);
    assert_eq!(counters.active(false).peak_bytes(), 1_500);

    counters.active(false).reset_peak();
    assert_eq!(counters.active(false).peak_bytes(), 1_000);
    assert_eq!(counters.active(true).peak_bytes(), 1_800);

    counters.active(true).reset_peak();
    assert_eq!(counters.active(true).peak_bytes(), 1_300);
}
