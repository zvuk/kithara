use crate::common::tokio::backend_mirror::delegate_rwlock;

type BackendReadGuard<'a, T> = parking_lot::RwLockReadGuard<'a, T>;
type BackendRwLock<T> = parking_lot::RwLock<T>;
type BackendWriteGuard<'a, T> = parking_lot::RwLockWriteGuard<'a, T>;

delegate_rwlock!(pub(crate), BackendRwLock, BackendReadGuard, BackendWriteGuard);
