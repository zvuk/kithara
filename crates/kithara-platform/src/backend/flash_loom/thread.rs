use core::num::NonZeroUsize;

pub use crate::{common::time::Duration, loom::thread::JoinHandle};
use crate::{common::tokio::backend_mirror::loom_thread_mirror, loom::thread as backend};

pub type Thread = ::loom::thread::Thread;
pub type ThreadId = ::loom::thread::ThreadId;

loom_thread_mirror!(flash_loom);
