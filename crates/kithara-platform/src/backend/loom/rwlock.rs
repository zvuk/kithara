use crate::{common::tokio::backend_mirror::delegate_rwlock, loom::sync::rwlock as backend};

type BackendReadGuard<'a, T> = backend::RwLockReadGuard<'a, T>;
type BackendRwLock<T> = backend::RwLock<T>;
type BackendWriteGuard<'a, T> = backend::RwLockWriteGuard<'a, T>;

delegate_rwlock!(pub, BackendRwLock, BackendReadGuard, BackendWriteGuard);
