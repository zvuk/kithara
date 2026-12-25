use std::future::Future;

use kithara_apple::foundation::{
    ns::{
        NSOperationQueue, NSUInteger, NSURLSession, NSURLSessionConfiguration,
        NSURLSessionDataTask, NSURLSessionTask,
    },
    objc::rc::{Retained, autoreleasepool},
    urlsession::{self, UrlSessionDelegate},
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, OnceLock},
    tokio::sync::oneshot,
};

use super::{
    delegate::{AppleSessionEvents, StreamState, make_delegate},
    request::AppleRequest,
    stream::{AppleBodyQueue, AppleStreamResponse, StartedStream, wait_for_stream_head},
};
use crate::{
    backend::pooled::ByteBuffers,
    error::{NetError, NetResult},
    metrics::ConnectionMetrics,
    types::{NetOptions, accept_encoding_value},
};

pub(super) type TaskId = NSUInteger;

#[derive(Clone, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from_ref = NetOptions)]
struct SharedSessionKey {
    is_insecure: bool,
}

#[derive(Clone)]
struct SharedSession {
    events: Arc<AppleSessionEvents>,
    _delegate: Retained<UrlSessionDelegate>,
    session: Retained<NSURLSession>,
    key: SharedSessionKey,
    generation: u64,
}

struct SessionSlot {
    shared: SharedSession,
    used: bool,
}

#[derive(Default)]
struct SessionRegistry {
    next_generation: u64,
    slots: Vec<SessionSlot>,
}

#[derive(Clone)]
pub(crate) struct AppleSession {
    buffers: ByteBuffers,
    connection_metrics: ConnectionMetrics,
    key: SharedSessionKey,
    accept_encoding: String,
    body_queue_capacity: usize,
    body_queue_resume_at: usize,
}

impl AppleSession {
    pub(crate) fn new<S>(
        options: &NetOptions,
        pools: PoolRegion<S>,
        connection_metrics: ConnectionMetrics,
    ) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let key = SharedSessionKey::from(options);
        let accept_encoding = accept_encoding_value(options.compression);

        Self {
            accept_encoding,
            connection_metrics,
            key,
            buffers: ByteBuffers::new(pools),
            body_queue_capacity: options.body_queue_capacity,
            body_queue_resume_at: options.body_queue_resume_at,
        }
    }

    fn start_stream(
        &self,
        request: AppleRequest,
        shared: &SharedSession,
    ) -> NetResult<StartedStream> {
        let (head_sender, head_receiver) = oneshot::channel();
        let accept_encoding = request.accept_encoding();
        let request = request.into_ns_request(&self.accept_encoding)?;
        autoreleasepool(move |_| {
            let data_task = shared.session.dataTaskWithRequest(&request);
            let task: AppleTask = data_task.into();
            let body_queue = Arc::new(AppleBodyQueue::new(
                task.clone(),
                self.body_queue_capacity,
                self.body_queue_resume_at,
                self.buffers.clone(),
            ));
            let task_id = task.id();
            shared
                .events
                .register_metrics(task_id, self.connection_metrics.clone());
            shared.events.register_stream(
                task_id,
                StreamState {
                    accept_encoding,
                    body_queue: Some(Arc::clone(&body_queue)),
                    head_sender: Some(head_sender),
                },
            );
            task.resume();

            Ok(StartedStream {
                task,
                body_queue,
                head_receiver,
                task_id,
            })
        })
    }

    pub(crate) fn stream(
        &self,
        request: AppleRequest,
        cancel: CancelToken,
        fresh_session: bool,
    ) -> impl Future<Output = NetResult<AppleStreamResponse>> + Send {
        let shared = acquire_session(&self.key, fresh_session);
        let started = self.start_stream(request, &shared);
        let key = self.key.clone();
        let generation = shared.generation;
        let events = shared.events;
        async move {
            let started = started?;
            let result = wait_for_stream_head(started, events, cancel).await;
            if matches!(&result, Err(NetError::Timeout | NetError::Network(_))) {
                invalidate_generation(&key, generation);
            }
            result
        }
    }
}

impl SharedSession {
    fn new(key: SharedSessionKey, generation: u64) -> Self {
        autoreleasepool(|_| {
            let events = AppleSessionEvents::new(key.is_insecure);
            let delegate = make_delegate(&events);
            let configuration = NSURLSessionConfiguration::ephemeralSessionConfiguration();
            let queue = NSOperationQueue::new();
            queue.setMaxConcurrentOperationCount(1);
            let session = urlsession::session_with_delegate(&configuration, &delegate, &queue);

            Self {
                events,
                session,
                key,
                generation,
                _delegate: delegate,
            }
        })
    }
}

impl SessionRegistry {
    fn acquire(
        &mut self,
        key: &SharedSessionKey,
        fresh_session: bool,
    ) -> (SharedSession, Option<SharedSession>) {
        if let Some(index) = self.slots.iter().position(|slot| slot.shared.key == *key) {
            if !fresh_session || !self.slots[index].used {
                self.slots[index].used = true;
                return (self.slots[index].shared.clone(), None);
            }
            let next = allocate_session(&mut self.next_generation, key.clone());
            let old = std::mem::replace(&mut self.slots[index].shared, next.clone());
            self.slots[index].used = true;
            return (next, Some(old));
        }

        let next = allocate_session(&mut self.next_generation, key.clone());
        self.slots.push(SessionSlot {
            shared: next.clone(),
            used: true,
        });
        (next, None)
    }

    fn invalidate_generation(
        &mut self,
        key: &SharedSessionKey,
        failed_generation: u64,
    ) -> Option<SharedSession> {
        let index = self.slots.iter().position(|slot| {
            slot.shared.key == *key && slot.shared.generation == failed_generation
        })?;
        let next = allocate_session(&mut self.next_generation, key.clone());
        let old = std::mem::replace(&mut self.slots[index].shared, next);
        self.slots[index].used = false;
        Some(old)
    }
}

fn allocate_session(next_generation: &mut u64, key: SharedSessionKey) -> SharedSession {
    let generation = *next_generation;
    *next_generation = next_generation.wrapping_add(1);
    SharedSession::new(key, generation)
}

fn registry() -> &'static Mutex<SessionRegistry> {
    static SESSIONS: OnceLock<Mutex<SessionRegistry>> = OnceLock::new();
    SESSIONS.get_or_init(Mutex::default)
}

fn acquire_session(key: &SharedSessionKey, fresh_session: bool) -> SharedSession {
    let (shared, old) = {
        let mut sessions = registry().lock();
        sessions.acquire(key, fresh_session)
    };
    if let Some(old) = old {
        old.session.finishTasksAndInvalidate();
    }
    shared
}

fn invalidate_generation(key: &SharedSessionKey, failed_generation: u64) {
    let old = {
        let mut sessions = registry().lock();
        sessions.invalidate_generation(key, failed_generation)
    };
    if let Some(old) = old {
        old.session.finishTasksAndInvalidate();
    }
}

#[cfg(test)]
pub(super) fn current_session_ptr(options: &NetOptions) -> usize {
    let key = SharedSessionKey::from(options);
    let mut sessions = registry().lock();
    if let Some(slot) = sessions.slots.iter().find(|slot| slot.shared.key == key) {
        return Retained::as_ptr(&slot.shared.session) as usize;
    }
    let (shared, _) = sessions.acquire(&key, false);
    drop(sessions);
    Retained::as_ptr(&shared.session) as usize
}

/// SAFETY: `AppleTask` wraps an `NSURLSessionDataTask` through its
/// `NSURLSessionTask` superclass. Apple documents URL session tasks as safe to
/// use from more than one thread. Moving the retained task across await points
/// is sound under that Foundation contract.
#[derive(Clone)]
pub(super) struct AppleTask {
    task: Retained<NSURLSessionTask>,
}

impl From<Retained<NSURLSessionDataTask>> for AppleTask {
    fn from(task: Retained<NSURLSessionDataTask>) -> Self {
        Self {
            task: task.into_super(),
        }
    }
}

impl AppleTask {
    delegate::delegate! {
        to self.task {
            pub(super) fn cancel(&self);
            #[call(taskIdentifier)]
            pub(super) fn id(&self) -> TaskId;
            pub(super) fn resume(&self);
            pub(super) fn suspend(&self);
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_apple::foundation::ns::NSData;
    use kithara_test_utils::kithara;

    use super::{super::response::copy_data, *};
    use crate::NetError;

    fn finish_registry(registry: SessionRegistry) {
        for slot in registry.slots {
            slot.shared.session.finishTasksAndInvalidate();
        }
    }

    #[kithara::test(platform = apple, native)]
    fn fresh_session_rotation_replaces_cached_session_for_subsequent_requests() {
        let mut sessions = SessionRegistry::default();
        let key = SharedSessionKey::from(&NetOptions::default());
        let (first, old) = sessions.acquire(&key, false);
        assert!(old.is_none());

        let (rotated, old) = sessions.acquire(&key, true);
        let old = old.expect("fresh request must retire the previous session");
        assert_eq!(rotated.key, first.key);
        assert_ne!(
            Retained::as_ptr(&rotated.session),
            Retained::as_ptr(&first.session)
        );
        assert_eq!(
            Retained::as_ptr(&old.session),
            Retained::as_ptr(&first.session)
        );
        old.session.finishTasksAndInvalidate();

        let (normal, extra_old) = sessions.acquire(&key, false);
        assert!(extra_old.is_none());
        assert_eq!(
            Retained::as_ptr(&normal.session),
            Retained::as_ptr(&rotated.session)
        );
        finish_registry(sessions);
    }

    #[kithara::test(platform = apple, native)]
    fn invalidate_generation_rotates_once_and_reuses_untouched_replacement() {
        let mut sessions = SessionRegistry::default();
        let key = SharedSessionKey::from(&NetOptions::default());
        let (first, _) = sessions.acquire(&key, false);

        let retired = sessions
            .invalidate_generation(&key, first.generation)
            .expect("matching generation must rotate");
        assert_eq!(
            Retained::as_ptr(&retired.session),
            Retained::as_ptr(&first.session)
        );
        retired.session.finishTasksAndInvalidate();

        assert!(
            sessions
                .invalidate_generation(&key, first.generation)
                .is_none(),
            "duplicate invalidation of a retired generation must be a no-op"
        );

        let (replacement, old) = sessions.acquire(&key, true);
        assert!(
            old.is_none(),
            "fresh request must reuse an untouched replacement session"
        );
        assert_ne!(
            Retained::as_ptr(&replacement.session),
            Retained::as_ptr(&first.session)
        );
        finish_registry(sessions);
    }

    #[kithara::test(platform = apple, native)]
    fn idle_pool_capacity_leaves_the_native_connection_limit_unchanged() {
        let ephemeral_default = NSURLSessionConfiguration::ephemeralSessionConfiguration()
            .HTTPMaximumConnectionsPerHost();
        let mut sessions = SessionRegistry::default();
        let first_key =
            SharedSessionKey::from(&NetOptions::builder().pool_max_idle_per_host(0).build());
        let (first, _) = sessions.acquire(&first_key, false);

        for idle in [0usize, 8, 40] {
            let options = NetOptions::builder().pool_max_idle_per_host(idle).build();
            let key = SharedSessionKey::from(&options);
            let (shared, _) = sessions.acquire(&key, false);
            let limit = shared
                .session
                .configuration()
                .HTTPMaximumConnectionsPerHost();
            assert_eq!(
                limit, ephemeral_default,
                "pool_max_idle_per_host={idle} must not change HTTPMaximumConnectionsPerHost; \
                 URLSession owns its connection pool and exposes no idle-pool bound"
            );
            assert_eq!(
                Retained::as_ptr(&shared.session),
                Retained::as_ptr(&first.session),
                "pool_max_idle_per_host={idle} must reuse the one NSURLSession of its TLS policy"
            );
        }
        finish_registry(sessions);
    }

    #[kithara::test(platform = apple, native)]
    fn secure_and_insecure_options_rekey_the_shared_session() {
        let secure = NetOptions::default();
        let insecure = NetOptions::builder().is_insecure(true).build();
        let secure_key = SharedSessionKey::from(&secure);
        let insecure_key = SharedSessionKey::from(&insecure);

        assert_ne!(
            secure_key, insecure_key,
            "is_insecure must still rekey the shared URLSession"
        );

        let mut sessions = SessionRegistry::default();
        let (secure_session, _) = sessions.acquire(&secure_key, false);
        let (insecure_session, _) = sessions.acquire(&insecure_key, false);
        assert_ne!(
            Retained::as_ptr(&secure_session.session),
            Retained::as_ptr(&insecure_session.session),
            "secure and insecure options must get distinct NSURLSessions"
        );
        let (repeat_secure, _) = sessions.acquire(&secure_key, false);
        let (repeat_insecure, _) = sessions.acquire(&insecure_key, false);
        assert_eq!(
            Retained::as_ptr(&repeat_secure.session),
            Retained::as_ptr(&secure_session.session),
            "a repeated secure lookup must reuse its NSURLSession"
        );
        assert_eq!(
            Retained::as_ptr(&repeat_insecure.session),
            Retained::as_ptr(&insecure_session.session),
            "a repeated insecure lookup must reuse its NSURLSession"
        );
        finish_registry(sessions);
    }

    #[kithara::test(platform = apple, native)]
    fn configured_byte_pool_reaches_response_copy_path() {
        let pools = crate::test_pools::pools_with_budget(64);
        let options = NetOptions::default();
        let session = AppleSession::new(&options, pools.clone(), ConnectionMetrics::default());
        let data = NSData::with_bytes(b"abc");

        let bytes = copy_data(&data, &session.buffers).expect("copy into configured pool");
        assert_eq!(&bytes[..], b"abc");
        assert!(pools.stats().allocated_bytes > 0);
        let ptr = bytes.as_ptr();
        drop(bytes);

        let bytes = copy_data(&data, &session.buffers).expect("reuse configured pool");
        assert_eq!(&bytes[..], b"abc");
        assert_eq!(bytes.as_ptr(), ptr);
    }

    #[kithara::test(platform = apple, native)]
    fn response_copy_reports_byte_budget_exhaustion() {
        let buffers = ByteBuffers::new(crate::test_pools::pools_with_budget(1));
        let data = NSData::with_bytes(b"ab");

        let error = copy_data(&data, &buffers).expect_err("budget must reject two-byte body");
        assert!(matches!(error, NetError::Network(message) if message.contains("budget")));
    }
}
