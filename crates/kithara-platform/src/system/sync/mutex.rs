use parking_lot::lock_api::MutexGuard as LockApiGuard;

pub use crate::common::error::NotAvailable;
use crate::common::tokio::backend_mirror::delegate_mutex;

type BackendGuard<'a, T> = parking_lot::MutexGuard<'a, T>;
type BackendMutex<T> = parking_lot::Mutex<T>;

delegate_mutex!(@parking_lot, pub, BackendMutex, BackendGuard, LockApiGuard);

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::Mutex;

    #[kithara::test(native)]
    fn unlocked_releases_and_relocks() {
        let m = Mutex::new(1);
        let mut g = m.lock();
        g.unlocked(|| {
            *m.lock() += 1;
        });
        assert!(m.try_lock().is_err());
        assert_eq!(*g, 2);
        drop(g);
        assert!(m.try_lock().is_ok());
    }
}
