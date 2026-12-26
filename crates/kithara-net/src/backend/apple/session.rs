use std::future::Future;

use kithara_apple::foundation::{
    ns::{
        NSMutableURLRequest, NSOperationQueue, NSUInteger, NSURLSession, NSURLSessionConfiguration,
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
    types::{AcceptEncodingPolicy, NetOptions, accept_encoding_value},
};

pub(super) type TaskId = NSUInteger;

#[derive(Clone, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from_ref = NetOptions)]
struct SharedSessionKey {
    is_insecure: bool,
}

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

struct StartedOnSession {
    events: Arc<AppleSessionEvents>,
    generation: u64,
    started: StartedStream,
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
        registry: &Mutex<SessionRegistry>,
        request: AppleRequest,
        fresh_session: bool,
    ) -> NetResult<StartedOnSession> {
        let accept_encoding = request.accept_encoding();
        let request = request.into_ns_request(&self.accept_encoding)?;
        let started = autoreleasepool(move |_| {
            let (started, old) =
                registry
                    .lock()
                    .start_stream_locked(self, &request, accept_encoding, fresh_session);
            if let Some(old) = old {
                old.session.finishTasksAndInvalidate();
            }
            started
        });
        Ok(started)
    }

    pub(crate) fn stream(
        &self,
        request: AppleRequest,
        cancel: CancelToken,
        fresh_session: bool,
    ) -> impl Future<Output = NetResult<AppleStreamResponse>> + Send {
        let started = self.start_stream(registry(), request, fresh_session);
        let key = self.key.clone();
        async move {
            let StartedOnSession {
                events,
                generation,
                started,
            } = started?;
            let result = wait_for_stream_head(started, events, cancel).await;
            if matches!(&result, Err(NetError::Timeout | NetError::Network(_))) {
                invalidate_generation_in(registry(), &key, generation);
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
    fn start_stream_locked(
        &mut self,
        apple: &AppleSession,
        request: &NSMutableURLRequest,
        accept_encoding: AcceptEncodingPolicy,
        fresh_session: bool,
    ) -> (StartedOnSession, Option<SharedSession>) {
        let (head_sender, head_receiver) = oneshot::channel();
        let (shared, old) = self.acquire(&apple.key, fresh_session);
        let data_task = shared.session.dataTaskWithRequest(request);
        let task: AppleTask = data_task.into();
        let body_queue = Arc::new(AppleBodyQueue::new(
            task.clone(),
            apple.body_queue_capacity,
            apple.body_queue_resume_at,
            apple.buffers.clone(),
        ));
        let task_id = task.id();
        shared
            .events
            .register_metrics(task_id, apple.connection_metrics.clone());
        shared.events.register_stream(
            task_id,
            StreamState {
                accept_encoding,
                body_queue: Some(Arc::clone(&body_queue)),
                head_sender: Some(head_sender),
            },
        );
        task.resume();

        let started = StartedOnSession {
            events: Arc::clone(&shared.events),
            generation: shared.generation,
            started: StartedStream {
                task,
                body_queue,
                head_receiver,
                task_id,
            },
        };
        (started, old)
    }

    fn acquire(
        &mut self,
        key: &SharedSessionKey,
        fresh_session: bool,
    ) -> (&SharedSession, Option<SharedSession>) {
        if let Some(index) = self.slots.iter().position(|slot| slot.shared.key == *key) {
            if !fresh_session || !self.slots[index].used {
                self.slots[index].used = true;
                return (&self.slots[index].shared, None);
            }
            let next = allocate_session(&mut self.next_generation, key.clone());
            let old = std::mem::replace(&mut self.slots[index].shared, next);
            self.slots[index].used = true;
            return (&self.slots[index].shared, Some(old));
        }

        let next = allocate_session(&mut self.next_generation, key.clone());
        self.slots.push(SessionSlot {
            shared: next,
            used: true,
        });
        let last = self
            .slots
            .last()
            .expect("invariant: slot was just pushed to the registry");
        (&last.shared, None)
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

fn invalidate_generation_in(
    registry: &Mutex<SessionRegistry>,
    key: &SharedSessionKey,
    failed_generation: u64,
) {
    let old = registry
        .lock()
        .invalidate_generation(key, failed_generation);
    if let Some(old) = old {
        autoreleasepool(|_| {
            old.session.finishTasksAndInvalidate();
        });
    }
}

#[cfg(test)]
impl SessionRegistry {
    fn current_session_ptr(&mut self, key: &SharedSessionKey) -> usize {
        if let Some(slot) = self.slots.iter().find(|slot| slot.shared.key == *key) {
            return Retained::as_ptr(&slot.shared.session) as usize;
        }
        let (shared, _) = self.acquire(key, false);
        Retained::as_ptr(&shared.session) as usize
    }
}

#[cfg(test)]
pub(super) fn current_session_ptr(options: &NetOptions) -> usize {
    let key = SharedSessionKey::from(options);
    registry().lock().current_session_ptr(&key)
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
    use std::sync::Barrier;

    use axum::{Router, routing::get};
    use futures::{StreamExt, future::join};
    use kithara_apple::foundation::ns::NSData;
    use kithara_platform::tokio::task::spawn_sync;
    use kithara_test_utils::{TestHttpServer, kithara};

    use super::*;
    use crate::{
        ByteStream, NetError,
        backend::apple::{request::Method, response::copy_data},
    };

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
        let first_ptr = Retained::as_ptr(&first.session) as usize;
        let first_key = first.key.clone();

        let (rotated, old) = sessions.acquire(&key, true);
        let old = old.expect("fresh request must retire the previous session");
        assert_eq!(rotated.key, first_key);
        assert_ne!(Retained::as_ptr(&rotated.session) as usize, first_ptr);
        assert_eq!(Retained::as_ptr(&old.session) as usize, first_ptr);
        let rotated_ptr = Retained::as_ptr(&rotated.session) as usize;
        old.session.finishTasksAndInvalidate();

        let (normal, extra_old) = sessions.acquire(&key, false);
        assert!(extra_old.is_none());
        assert_eq!(Retained::as_ptr(&normal.session) as usize, rotated_ptr);
        finish_registry(sessions);
    }

    #[kithara::test(platform = apple, native)]
    fn invalidate_generation_rotates_once_and_reuses_untouched_replacement() {
        let mut sessions = SessionRegistry::default();
        let key = SharedSessionKey::from(&NetOptions::default());
        let (first, _) = sessions.acquire(&key, false);
        let first_ptr = Retained::as_ptr(&first.session) as usize;
        let first_generation = first.generation;

        let retired = sessions
            .invalidate_generation(&key, first_generation)
            .expect("matching generation must rotate");
        assert_eq!(Retained::as_ptr(&retired.session) as usize, first_ptr);
        retired.session.finishTasksAndInvalidate();

        assert!(
            sessions
                .invalidate_generation(&key, first_generation)
                .is_none(),
            "duplicate invalidation of a retired generation must be a no-op"
        );

        let (replacement, old) = sessions.acquire(&key, true);
        assert!(
            old.is_none(),
            "fresh request must reuse an untouched replacement session"
        );
        assert_ne!(Retained::as_ptr(&replacement.session) as usize, first_ptr);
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
        let first_ptr = Retained::as_ptr(&first.session) as usize;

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
                Retained::as_ptr(&shared.session) as usize,
                first_ptr,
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
        let secure_ptr = Retained::as_ptr(&secure_session.session) as usize;
        let (insecure_session, _) = sessions.acquire(&insecure_key, false);
        let insecure_ptr = Retained::as_ptr(&insecure_session.session) as usize;
        assert_ne!(
            secure_ptr, insecure_ptr,
            "secure and insecure options must get distinct NSURLSessions"
        );
        let (repeat_secure, _) = sessions.acquire(&secure_key, false);
        let repeat_secure_ptr = Retained::as_ptr(&repeat_secure.session) as usize;
        let (repeat_insecure, _) = sessions.acquire(&insecure_key, false);
        assert_eq!(
            repeat_secure_ptr, secure_ptr,
            "a repeated secure lookup must reuse its NSURLSession"
        );
        assert_eq!(
            Retained::as_ptr(&repeat_insecure.session) as usize,
            insecure_ptr,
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

    fn probe_request(url: &url::Url) -> AppleRequest {
        AppleRequest::new(
            url,
            Method::Get,
            None,
            None,
            None,
            AcceptEncodingPolicy::Identity,
        )
        .expect("request")
    }

    #[kithara::test(platform = apple, native, tokio, multi_thread, timeout(Long))]
    async fn concurrent_stream_start_and_session_rotation_complete_every_task() {
        let server =
            TestHttpServer::new(Router::new().route("/probe", get(|| async { "ok" }))).await;
        let local_registry = Arc::new(Mutex::new(SessionRegistry::default()));
        let options = NetOptions::default();
        let key = SharedSessionKey::from(&options);
        let apple_session = AppleSession::new(
            &options,
            crate::test_pools::pools(),
            ConnectionMetrics::default(),
        );
        let url = server.url("/probe");
        let barrier = Arc::new(Barrier::new(2));

        let worker_a = {
            let registry = Arc::clone(&local_registry);
            let session = apple_session.clone();
            let url = url.clone();
            let barrier = Arc::clone(&barrier);
            spawn_sync(move || {
                let mut started = Vec::with_capacity(16);
                for _ in 0..16 {
                    barrier.wait();
                    started.push(
                        session
                            .start_stream(&registry, probe_request(&url), false)
                            .expect("normal start"),
                    );
                }
                started
            })
        };
        let worker_b = {
            let registry = Arc::clone(&local_registry);
            spawn_sync(move || {
                let mut started = Vec::with_capacity(16);
                for round in 0..16 {
                    barrier.wait();
                    let item = apple_session
                        .start_stream(&registry, probe_request(&url), true)
                        .expect("fresh start");
                    if round % 2 == 1 {
                        invalidate_generation_in(&registry, &key, item.generation);
                    }
                    started.push(item);
                }
                started
            })
        };

        let (started_a, started_b) = join(worker_a, worker_b).await;
        let mut started = started_a.expect("worker a");
        started.extend(started_b.expect("worker b"));
        for item in started {
            let response = wait_for_stream_head(item.started, item.events, CancelToken::never())
                .await
                .expect("started stream must open across rotation");
            assert_eq!(response.status, Some(200));
            let mut body = Vec::new();
            let mut stream = ByteStream::from(response);
            while let Some(chunk) = stream.next().await {
                body.extend_from_slice(chunk.expect("body chunk").as_ref());
            }
            assert_eq!(body, b"ok");
        }
        let rotations = local_registry.lock().next_generation;
        assert!(rotations >= 16);
        let registry = Arc::try_unwrap(local_registry)
            .ok()
            .expect("sole registry owner");
        finish_registry(std::mem::take(&mut *registry.lock()));
    }
}
