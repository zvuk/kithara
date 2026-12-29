#![forbid(unsafe_code)]

use core::fmt::Debug;

use kithara_platform::tokio::sync::broadcast::error::{RecvError, TryRecvError};

use crate::{Envelope, EventBus, EventMeta, TopicReceiver};

/// A value that can travel on its own channel.
///
/// Implemented only through `#[derive(Event)]` outside this crate; the
/// `derivable_event` idiom check denies a hand-written impl anywhere else.
pub trait Event: Clone + Debug + Send + Sync + 'static {
    /// Lowercase type name without the trailing `Event` suffix.
    const TOPIC: &'static str;

    /// Variant name for enums or type name for structs.
    fn kind(&self) -> &'static str;
}

/// One or more [`Event`] types a consumer wants on a single receiver.
///
/// Every `Event` is a one-member set through the blanket impl below; a
/// multi-member set is a consumer-local enum with `#[derive(EventSet)]`.
///
/// A multi-member receiver polls in declaration order and yields the first
/// queued event. Earlier members preempt later ones, giving no cross-member
/// order.
/// Publication order holds inside a member, which is where a consumer reads
/// it from - a one-member receiver.
pub trait EventSet: Sized + Send + 'static {
    type Receivers: Send;

    fn publish(bus: &EventBus, meta: EventMeta, event: Self);

    fn recv(
        rx: &mut Self::Receivers,
    ) -> impl Future<Output = Result<Envelope<Self>, RecvError>> + Send;

    fn subscribe(bus: &EventBus) -> Self::Receivers;

    /// # Errors
    /// Returns `Empty`, lag information, or `Closed` when all members close.
    fn try_recv(rx: &mut Self::Receivers) -> Result<Envelope<Self>, TryRecvError>;
}

impl<E: Event> EventSet for E {
    type Receivers = TopicReceiver<E>;

    fn publish(bus: &EventBus, meta: EventMeta, event: Self) {
        bus.publish_stamped(meta, event);
    }

    fn recv(
        rx: &mut Self::Receivers,
    ) -> impl Future<Output = Result<Envelope<Self>, RecvError>> + Send {
        rx.recv()
    }

    fn subscribe(bus: &EventBus) -> Self::Receivers {
        TopicReceiver::new(bus)
    }

    fn try_recv(rx: &mut Self::Receivers) -> Result<Envelope<Self>, TryRecvError> {
        rx.try_recv()
    }
}
