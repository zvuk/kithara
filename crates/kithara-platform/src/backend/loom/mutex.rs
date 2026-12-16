use crate::{
    common::{error::NotAvailable, tokio::backend_mirror::delegate_mutex},
    loom::sync as backend,
};

type BackendGuard<'a, T> = backend::MutexGuard<'a, T>;
type BackendMutex<T> = backend::Mutex<T>;

delegate_mutex!(@loom, pub, BackendMutex, BackendGuard);
