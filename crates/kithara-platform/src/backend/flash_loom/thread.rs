use core::num::NonZeroUsize;

use crate::{backend::blocking::loom_thread_mirror, loom::thread as backend};
pub use crate::{common::time::Duration, loom::thread::JoinHandle};

pub type Thread = ::loom::thread::Thread;
pub type ThreadId = ::loom::thread::ThreadId;

loom_thread_mirror!(flash_loom);
