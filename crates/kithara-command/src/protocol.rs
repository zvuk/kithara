use std::{convert::Infallible, fmt::Debug, num::NonZeroU64};

/// Number a channel gives a batch when it is sent.
///
/// Numbers start at one and grow in send order, so a receipt names the batch
/// it answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Seq(NonZeroU64);

impl Seq {
    pub(crate) const FIRST: Self = Self(NonZeroU64::MIN);

    delegate::delegate! {
        to self.0 {
            /// The number as an integer, for logs and probes.
            #[must_use]
            pub fn get(self) -> u64;
            /// Adds an offset without wrapping the sequence.
            #[must_use]
            #[expr($.map(Self))]
            pub fn checked_add(self, offset: u64) -> Option<Self>;
        }
    }

    pub(crate) fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Moment a batch applies at, in the executor's clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum When<T> {
    /// The start of the first block the executor renders after the batch
    /// arrives.
    Next,
    /// This frame; a frame the executor already passed makes the batch late.
    At(T),
    /// An event in the executor's stream names the moment. Ordered after every timed batch.
    Deferred,
}

impl<T> Default for When<T> {
    /// The nearest moment: the next block.
    fn default() -> Self {
        Self::Next
    }
}

/// Something whose time a batch shifts, such as a deck slot or a transport.
pub trait Target: Copy {
    /// Position of this target among the targets a channel tracks.
    fn index(self) -> usize;
}

impl Target for Infallible {
    fn index(self) -> usize {
        match self {}
    }
}

/// Types one executor speaks: its commands, targets, clock and answers.
///
/// Every type is [`Debug`] so batches, receipts and send errors print in logs
/// and test failures. The clock is any ordered frame counter; the protocol
/// counts frames on it, so the clock type needs no trait of this crate.
pub trait Protocol {
    /// What the executor reports about a batch it applied.
    type Applied: Debug;
    /// The executor's frame counter.
    type Clock: Copy + Ord + Debug;
    /// One command the executor applies.
    type Command: Debug;
    /// Why the executor refused a due batch.
    type Refusal: Debug;
    /// A target whose time a batch shifts.
    type Target: Target + Debug;

    /// Whether a retained batch invalidates a prepared proposal at this level.
    ///
    /// Each side is the batch's number, its moment and the batch. Retained
    /// work the proposal already accounts for, or work that can only apply
    /// after it, leaves the proposal valid; by default every retained batch
    /// conflicts.
    #[must_use]
    fn conflicts(
        _proposal: (Seq, When<Self::Clock>, &Batch<Self>),
        _retained: (Seq, When<Self::Clock>, &Batch<Self>),
    ) -> bool
    where
        Self: Sized,
    {
        true
    }

    /// Moment at which a dispatched batch shifts its targets.
    /// The result must not precede `dispatch`.
    #[must_use]
    fn projection_when(
        dispatch: When<Self::Clock>,
        _commands: &[Self::Command],
    ) -> When<Self::Clock> {
        dispatch
    }

    /// Frames from `start` to `at`, or `None` when `at` comes before `start`.
    fn frames_since(at: Self::Clock, start: Self::Clock) -> Option<u64>;

    /// Whether `later` is the accepted replacement of `earlier` and `earlier`
    /// must not run. The later batch does not name `earlier` in its basis.
    /// Independent batches stay scheduled; ones that named `earlier` keep the
    /// generation `later` claims. The default replaces nothing.
    #[must_use]
    fn replaces(
        _later: (Seq, When<Self::Clock>, &Batch<Self>),
        _earlier: (Seq, When<Self::Clock>, &Batch<Self>),
    ) -> bool
    where
        Self: Sized,
    {
        false
    }
}

/// Commands applied together, and the basis they were computed from.
///
/// The basis lists every target the batch shifts, with the last batch expected
/// to shift it. Use `None` when no batch must have shifted it. Parameters
/// shift no time and carry an empty basis.
#[derive(Debug)]
pub struct Batch<P: Protocol> {
    /// Targets this batch shifts, each with the batch expected to shift it last.
    pub basis: Vec<(P::Target, Option<Seq>)>,
    /// Commands in the order the executor applies them.
    pub commands: Vec<P::Command>,
}
