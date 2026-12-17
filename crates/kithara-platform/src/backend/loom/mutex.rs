use crate::{backend::locks::delegate_mutex, common::error::NotAvailable, loom::sync as backend};

type BackendGuard<'a, T> = backend::MutexGuard<'a, T>;
type BackendMutex<T> = backend::Mutex<T>;

delegate_mutex!(@loom, pub, BackendMutex, BackendGuard);
