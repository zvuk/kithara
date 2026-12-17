//! `GateBackend` for thread parking.
//!
//! Stays in `common` so wasm can use it: the native `backend` module is not
//! compiled on that target.

/// `GateBackend` plus [`gate_instant`](crate::thread::gate_instant) for thread parking.
#[cfg(any(target_arch = "wasm32", not(feature = "flash")))]
macro_rules! thread_gate_backend {
    ($variant:ident) => {
        #[derive(Default)]
        pub(crate) enum GateBackend {
            #[default]
            $variant,
        }

        impl GateBackend {
            #[inline]
            pub(crate) fn park_timeout(&self, duration: Duration, _poll_posts: Option<u64>) {
                match self {
                    Self::$variant => park_timeout(duration),
                }
            }

            #[inline]
            pub(crate) const fn post(&self) {
                match self {
                    Self::$variant => {}
                }
            }

            #[inline]
            pub(crate) const fn posts(&self) -> u64 {
                match self {
                    Self::$variant => 0,
                }
            }

            #[inline]
            pub(crate) fn unpark(&self, _thread_id: u64, thread: Option<&Thread>) {
                match self {
                    Self::$variant => {
                        if let Some(thread) = thread {
                            unpark(thread);
                        }
                    }
                }
            }
        }

        #[inline]
        pub(crate) fn gate_instant(backend: &GateBackend) -> crate::time::Instant {
            match backend {
                GateBackend::$variant => crate::time::Instant::now(),
            }
        }
    };
}

#[cfg(any(target_arch = "wasm32", not(feature = "flash")))]
pub(crate) use thread_gate_backend;
