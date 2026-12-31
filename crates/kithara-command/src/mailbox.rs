use std::{mem, task::Waker};

#[cfg(target_arch = "wasm32")]
use kithara_platform::time::timeout;
use kithara_platform::{
    sync::{Arc, Mutex, mpsc, mpsc::RecvTimeoutError},
    time::Instant,
};

use crate::protocol::Seq;

/// The owner dropped its mailbox, so a post reaches no one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the owner dropped its mailbox")]
pub struct PostError;

/// Why a post did not apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused<R> {
    /// The owner refused it for a reason of its own domain.
    Owner(R),
    /// The owner dropped it without answering, or dropped its mailbox with
    /// the post still in it.
    Unanswered,
}

enum Holder {
    Nobody,
    Executor(Waker),
    Gone,
}

struct State<C, R, T> {
    holder: Holder,
    posts: Vec<Post<C, R, T>>,
    next: Seq,
}

#[must_use]
pub fn mailbox<C, R>() -> (Postbox<C, R>, Mailbox<C, R>) {
    answering_mailbox()
}

type Halves<C, R, T> = (Postbox<C, R, T>, Mailbox<C, R, T>);

/// A mailbox whose owner answers an accepted post with a `T`.
#[must_use]
pub fn answering_mailbox<C, R, T>() -> Halves<C, R, T> {
    let state = Arc::new(Mutex::new(State {
        holder: Holder::Nobody,
        posts: Vec::new(),
        next: Seq::FIRST,
    }));
    (
        Postbox {
            state: Arc::clone(&state),
        },
        Mailbox { state },
    )
}

/// Posting half of a mailbox. Every clone posts into the same queue, so the
/// owner runs posts from all of them in the order they were posted.
pub struct Postbox<C, R, T = ()> {
    state: Arc<Mutex<State<C, R, T>>>,
}

impl<C, R, T> Clone for Postbox<C, R, T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<C, R, T> Postbox<C, R, T> {
    #[must_use]
    pub fn is_closed(&self) -> bool {
        matches!(self.state.lock().holder, Holder::Gone)
    }

    /// Queues `command` for the owner, wakes the executor that holds it, and
    /// returns the ticket its answer comes to. A post made while no executor
    /// holds the owner waits for the next one. Posts are numbered as they are
    /// queued, so their numbers grow in the order the owner runs them.
    ///
    /// # Errors
    ///
    /// Returns [`PostError`] once the owner dropped its mailbox; the command
    /// is dropped.
    pub fn post(&self, command: C) -> Result<Ticket<R, T>, PostError> {
        let (answer, answered) = mpsc::channel();
        let mut state = self.state.lock();
        let waker = match &state.holder {
            Holder::Gone => return Err(PostError),
            Holder::Nobody => None,
            Holder::Executor(waker) => Some(waker.clone()),
        };
        let seq = state.next;
        state.next = seq.next();
        state.posts.push(Post {
            command,
            answer: Answer(answer),
        });
        drop(state);
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(Ticket { seq, answered })
    }
}

/// Where a post's answer comes. Dropping it gives the answer up; the owner
/// runs the post all the same.
pub struct Ticket<R, T = ()> {
    seq: Seq,
    answered: mpsc::Receiver<Result<T, R>>,
}

impl<R, T> Ticket<R, T> {
    #[must_use]
    pub fn seq(&self) -> Seq {
        self.seq
    }

    /// Waits until `deadline` for the owner to answer the post. Never call it on the thread
    /// whose executor holds the owner: the answer would never come.
    ///
    /// # Errors
    ///
    /// Returns the ticket intact when the deadline expires. An answer contains
    /// the owner's refusal, or [`Refused::Unanswered`] when the post went unanswered.
    pub fn wait_until(self, deadline: Instant) -> Result<Result<T, Refused<R>>, Self> {
        match self.answered.recv_timeout(deadline) {
            Ok(answer) => Ok(answer.map_err(Refused::Owner)),
            Err(RecvTimeoutError::Disconnected) => Ok(Err(Refused::Unanswered)),
            Err(RecvTimeoutError::Timeout) => Err(self),
            #[cfg(target_arch = "wasm32")]
            Err(_) => Ok(Err(Refused::Unanswered)),
        }
    }

    /// Awaits an owner reply on WASM without blocking the browser executor.
    ///
    /// # Errors
    /// Returns the ticket intact at `deadline`, the owner's refusal, or
    /// [`Refused::Unanswered`] when the reply channel closes.
    #[cfg(target_arch = "wasm32")]
    pub async fn wait_until_async(self, deadline: Instant) -> Result<Result<T, Refused<R>>, Self> {
        match timeout(
            deadline.saturating_duration_since(Instant::now()),
            self.answered.recv_async(),
        )
        .await
        {
            Ok(Ok(answer)) => Ok(answer.map_err(Refused::Owner)),
            Ok(Err(_)) => Ok(Err(Refused::Unanswered)),
            Err(_) => Err(self),
        }
    }
}

pub struct Post<C, R, T = ()> {
    pub command: C,
    pub answer: Answer<R, T>,
}

/// The answer to one post. Dropping it unanswered leaves the post
/// [`Refused::Unanswered`].
pub struct Answer<R, T = ()>(mpsc::Sender<Result<T, R>>);

impl<R, T> Answer<R, T> {
    pub fn answer(self, outcome: Result<T, R>) {
        let _ = self.0.send(outcome);
    }
}

pub struct Mailbox<C, R, T = ()> {
    state: Arc<Mutex<State<C, R, T>>>,
}

impl<C, R, T> Mailbox<C, R, T> {
    pub fn drain(&mut self) -> impl Iterator<Item = Post<C, R, T>> + use<C, R, T> {
        mem::take(&mut self.state.lock().posts).into_iter()
    }

    /// Wakes `waker` after each post from now on, so the executor behind it
    /// drains the owner. Posts that waited for a holder are the executor's
    /// to drain once it holds the owner.
    pub fn hold(&mut self, waker: Waker) {
        self.state.lock().holder = Holder::Executor(waker);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.state.lock().posts.is_empty()
    }

    pub fn release(&mut self) {
        self.state.lock().holder = Holder::Nobody;
    }
}

impl<C, R, T> Drop for Mailbox<C, R, T> {
    fn drop(&mut self) {
        let posts = {
            let mut state = self.state.lock();
            state.holder = Holder::Gone;
            mem::take(&mut state.posts)
        };
        drop(posts);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{PostError, Refused, answering_mailbox, mailbox};
    use crate::wakes::waker;

    #[kithara::test(wasm, cfg(target_arch = "wasm32"))]
    async fn async_tickets_preserve_pending_deadlines_and_owner_outcomes() {
        use std::{pin::pin, task::Poll};

        use kithara_platform::time::{Duration, Instant};

        for outcome in [Ok(()), Err("refused")] {
            let (postbox, mut mailbox) = mailbox::<(), &str>();
            let ticket = postbox.post(()).unwrap();
            let waiting = ticket.wait_until_async(Instant::now() + Duration::from_secs(1));
            let mut waiting = pin!(waiting);
            assert!(matches!(futures::poll!(waiting.as_mut()), Poll::Pending));
            mailbox.drain().next().unwrap().answer.answer(outcome);
            assert_eq!(waiting.await.ok(), Some(outcome.map_err(Refused::Owner)));
        }

        let (postbox, mut mailbox) = mailbox::<(), &str>();
        let ticket = postbox.post(()).unwrap();
        let seq = ticket.seq();
        let pending = match ticket.wait_until_async(Instant::now()).await {
            Err(pending) => pending,
            Ok(_) => panic!("an unanswered ticket must reach its deadline"),
        };
        assert_eq!(pending.seq(), seq);
        mailbox.drain().next().unwrap().answer.answer(Ok(()));
        assert_eq!(
            pending.wait_until_async(Instant::now()).await.ok(),
            Some(Ok(()))
        );

        let ticket = postbox.post(()).unwrap();
        drop(mailbox.drain().next().unwrap().answer);
        assert_eq!(
            ticket.wait_until_async(Instant::now()).await.ok(),
            Some(Err(Refused::Unanswered))
        );

        let ticket = postbox.post(()).unwrap();
        let mut waiting =
            Box::pin(ticket.wait_until_async(Instant::now() + Duration::from_secs(1)));
        assert!(matches!(futures::poll!(waiting.as_mut()), Poll::Pending));
        drop(waiting);
        assert_eq!(
            mailbox.drain().count(),
            1,
            "canceling a wait keeps its post"
        );
    }

    #[kithara::test]
    fn is_empty_tracks_posts_without_taking_them() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        assert!(mailbox.is_empty());
        let ticket = postbox.post(7).expect("post into an empty mailbox");
        assert!(!mailbox.is_empty());
        let posts: Vec<_> = mailbox.drain().collect();
        assert!(mailbox.is_empty());
        assert_eq!(posts.len(), 1);
        assert_eq!(posts.first().expect("one posted command").command, 7);
        drop(ticket);
    }

    #[kithara::test]
    fn a_post_made_before_a_holder_waits_for_it() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        let (waker, wakes) = waker();

        drop(postbox.post(1).expect("an open mailbox takes the post"));
        mailbox.hold(waker);

        assert_eq!(wakes.count(), 0, "nobody held it to wake");
        assert_eq!(commands(&mut mailbox), [1]);
    }

    #[kithara::test(miri)]
    fn a_post_wakes_the_holder() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        let (waker, wakes) = waker();
        mailbox.hold(waker);

        drop(postbox.post(1).expect("a held mailbox takes the post"));

        assert_eq!(wakes.count(), 1, "one post, one wake");
    }

    #[kithara::test]
    fn the_holder_drains_posts_from_every_postbox_in_the_order_they_were_posted() {
        let (first, mut mailbox) = mailbox::<u32, ()>();
        let second = first.clone();
        mailbox.hold(waker().0);

        for (postbox, command) in [(&first, 1), (&second, 2), (&first, 3), (&second, 4)] {
            drop(
                postbox
                    .post(command)
                    .expect("a held mailbox takes the post"),
            );
        }

        assert_eq!(commands(&mut mailbox), [1, 2, 3, 4]);
        assert_eq!(mailbox.drain().count(), 0, "a drained post runs once");
    }

    #[kithara::test]
    fn posts_are_numbered_in_the_order_the_owner_drains_them() {
        let (first, mut mailbox) = mailbox::<(), u32>();
        let second = first.clone();
        let tickets = [&first, &second, &first, &second]
            .map(|postbox| postbox.post(()).expect("an open mailbox takes the post"));

        for (answer, post) in (1..).zip(mailbox.drain()) {
            post.answer.answer(Err(answer));
        }

        assert!(
            tickets.windows(2).all(|pair| pair[0].seq() < pair[1].seq()),
            "numbers grow in post order across postboxes"
        );
        let answers = tickets.map(|ticket| {
            ticket
                .wait_until(kithara_platform::time::Instant::now())
                .ok()
                .expect("answer is ready")
        });
        assert_eq!(answers, [1, 2, 3, 4].map(|n| Err(Refused::Owner(n))));
    }

    #[kithara::test]
    fn an_unanswered_live_post_keeps_its_ticket_after_the_deadline() {
        let (postbox, mut mailbox) = mailbox::<(), ()>();
        let ticket = postbox.post(()).expect("an open mailbox takes the post");
        let seq = ticket.seq();
        let ticket = ticket
            .wait_until(kithara_platform::time::Instant::now())
            .expect_err("the deadline returns the ticket");
        assert_eq!(ticket.seq(), seq);
        for post in mailbox.drain() {
            post.answer.answer(Ok(()));
        }
        assert_eq!(
            ticket
                .wait_until(kithara_platform::time::Instant::now())
                .ok()
                .expect("answer is ready"),
            Ok(())
        );
    }

    #[kithara::test]
    fn an_answered_post_reads_applied() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        let ticket = postbox.post(1).expect("an open mailbox takes the post");

        for post in mailbox.drain() {
            post.answer.answer(Ok(()));
        }

        assert_eq!(
            ticket
                .wait_until(kithara_platform::time::Instant::now())
                .ok()
                .expect("answer is ready"),
            Ok(())
        );
    }

    #[kithara::test]
    fn each_ticket_reads_the_value_the_owner_answered_its_own_post_with() {
        let (postbox, mut mailbox) = answering_mailbox::<u32, (), Option<u32>>();
        let tickets = [7, 0].map(|n| postbox.post(n).expect("an open mailbox takes the post"));

        for post in mailbox.drain() {
            post.answer
                .answer(Ok((post.command != 0).then_some(post.command)));
        }

        let now = kithara_platform::time::Instant::now();
        let answers = tickets.map(|ticket| ticket.wait_until(now).ok().expect("answer is ready"));
        assert_eq!(answers, [Ok(Some(7)), Ok(None)]);
    }

    #[kithara::test]
    fn a_post_the_owner_drops_unanswered_reads_unanswered() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        let ticket = postbox.post(1).expect("an open mailbox takes the post");

        drop(mailbox.drain().collect::<Vec<_>>());

        assert_eq!(
            ticket
                .wait_until(kithara_platform::time::Instant::now())
                .ok()
                .expect("answer is ready"),
            Err(Refused::Unanswered)
        );
    }

    #[kithara::test]
    fn a_post_after_release_wakes_no_one_and_waits_for_the_next_holder() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        let (released, released_wakes) = waker();
        mailbox.hold(released);

        mailbox.release();
        drop(postbox.post(1).expect("an open mailbox takes the post"));

        assert_eq!(released_wakes.count(), 0);
        mailbox.hold(waker().0);
        assert_eq!(commands(&mut mailbox), [1]);
    }

    #[kithara::test(miri)]
    fn a_dropped_mailbox_leaves_its_posts_unanswered_and_closes_its_postboxes() {
        let (postbox, mailbox) = mailbox::<u32, ()>();
        let ticket = postbox.post(1).expect("an open mailbox takes the post");

        drop(mailbox);

        assert_eq!(
            ticket
                .wait_until(kithara_platform::time::Instant::now())
                .ok()
                .expect("answer is ready"),
            Err(Refused::Unanswered)
        );
        assert_eq!(postbox.post(2).err(), Some(PostError));
    }

    #[kithara::test]
    fn a_postbox_reads_closed_only_once_the_owner_drops_its_mailbox() {
        let (postbox, mut mailbox) = mailbox::<u32, ()>();
        assert!(!postbox.is_closed(), "nobody holds it yet, but it is open");
        mailbox.hold(waker().0);
        mailbox.release();
        assert!(!postbox.is_closed(), "a released mailbox stays open");

        drop(mailbox);

        assert!(postbox.is_closed());
    }

    fn commands(mailbox: &mut super::Mailbox<u32, ()>) -> Vec<u32> {
        mailbox.drain().map(|post| post.command).collect()
    }
}
