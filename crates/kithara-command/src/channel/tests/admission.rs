use std::task::Context;

use super::{
    Batch, ChannelConfig, Frame, NonZeroUsize, Outcome, Poll, Protocol, Rejection, SendError, Seq,
    Slot, When, applied, batch, channel, kithara, outcomes, pair, run_block, send, waker,
};
use crate::{Publication, PublicationState};

#[kithara::test]
#[case::queued(false)]
#[case::retained(true)]
fn an_aborted_later_proposal_does_not_conflict_with_its_earlier_replacement(
    #[case] retained: bool,
) {
    let (mut sender, mut inbox) = pair(2, 0);
    let (old, mut votes) = Publication::new(NonZeroUsize::MIN);
    let cancelled = sender
        .propose(Frame(128), batch(1, &[]), votes.pop().expect("old vote"))
        .expect("later proposal");
    if retained {
        inbox.drain();
    }
    drop(old);
    let (mut replacement, mut votes) = Publication::new(NonZeroUsize::MIN);
    let accepted = sender
        .propose(Frame(64), batch(2, &[]), votes.pop().expect("new vote"))
        .expect("earlier replacement");
    assert!(inbox.prepare_timed(Frame(0), |_| Ok(())));
    assert_eq!(replacement.state(), PublicationState::Ready);
    assert_eq!(
        outcomes(&mut sender),
        [(cancelled, Outcome::Rejected(Rejection::Aborted))]
    );
    replacement
        .publish()
        .expect("live replacement is admissible");
    assert_eq!(run_block(&mut inbox, 64, 1), [(0, 2)]);
    assert_eq!(outcomes(&mut sender), [(accepted, applied(64))]);
    assert!(run_block(&mut inbox, 128, 1).is_empty());
    assert!(outcomes(&mut sender).is_empty());
    assert_eq!(sender.available(), 2);
}

#[kithara::test]
#[case::publish_first(true)]
#[case::expiry_first(false)]
fn timed_proposals_share_one_publish_or_expiry_decision(#[case] publish_first: bool) {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two unique votes");
    let (mut a, mut ai) = pair(1, 0);
    let (mut b, mut bi) = pair(1, 0);
    let sa = a
        .propose(Frame(64), batch(7, &[]), first)
        .expect("first proposal");
    let sb = b
        .propose(Frame(64), batch(8, &[]), second)
        .expect("second proposal");
    assert!(matches!(
        a.send(When::Next, batch(9, &[])),
        Err(SendError::Full(_))
    ));
    let (wake, wakes) = waker();
    assert!(
        owner
            .poll_ready(&mut Context::from_waker(&wake))
            .is_pending()
    );
    ai.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.state(), PublicationState::Preparing);
    bi.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.state(), PublicationState::Ready);
    assert_eq!(wakes.count(), 1);
    assert_eq!(
        owner.poll_ready(&mut Context::from_waker(&wake)),
        Poll::Ready(PublicationState::Ready)
    );
    assert!(run_block(&mut ai, 0, 64).is_empty());
    assert!(run_block(&mut bi, 0, 64).is_empty());
    if publish_first {
        owner.publish().expect("all prepared before expiry");
        assert_eq!(run_block(&mut ai, 64, 64), [(0, 7)]);
        assert_eq!(run_block(&mut bi, 64, 64), [(0, 8)]);
        assert_eq!(
            outcomes(&mut a),
            [(
                sa,
                Outcome::Applied {
                    at: Frame(64),
                    data: ()
                }
            )]
        );
        assert_eq!(
            outcomes(&mut b),
            [(
                sb,
                Outcome::Applied {
                    at: Frame(64),
                    data: ()
                }
            )]
        );
        assert_eq!(owner.state(), PublicationState::Published);
    } else {
        assert!(run_block(&mut ai, 64, 64).is_empty());
        assert_eq!(owner.publish(), Err(PublicationState::Aborted));
        bi.prepare_timed(Frame(0), |_| {
            panic!("a prepared vote is not validated twice")
        });
        assert!(run_block(&mut bi, 64, 64).is_empty());
        assert_eq!(
            outcomes(&mut a),
            [(sa, Outcome::Rejected(Rejection::Aborted))]
        );
        assert_eq!(
            outcomes(&mut b),
            [(sb, Outcome::Rejected(Rejection::Aborted))]
        );
    }
    assert_eq!((a.available(), b.available()), (1, 1));
    assert!(outcomes(&mut a).is_empty() && outcomes(&mut b).is_empty());
}

#[kithara::test]
#[case::last_vote_publishes(true)]
#[case::expiry_wins_first(false)]
fn a_standing_acceptance_publishes_on_the_last_vote(#[case] vote_first: bool) {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two unique votes");
    let (mut a, mut ai) = pair(1, 0);
    let (mut b, mut bi) = pair(1, 0);
    let sa = a
        .propose(Frame(64), batch(7, &[]), first)
        .expect("first proposal");
    let sb = b
        .propose(Frame(64), batch(8, &[]), second)
        .expect("second proposal");
    owner.publish_when_ready().expect("accepted in advance");
    ai.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.state(), PublicationState::Preparing);
    if vote_first {
        bi.prepare_timed(Frame(0), |_| Ok(()));
        assert_eq!(owner.state(), PublicationState::Published);
        assert_eq!(run_block(&mut ai, 64, 64), [(0, 7)]);
        assert_eq!(run_block(&mut bi, 64, 64), [(0, 8)]);
        assert!(
            matches!(outcomes(&mut a).as_slice(), [(seq, Outcome::Applied { .. })] if *seq == sa)
        );
        assert!(
            matches!(outcomes(&mut b).as_slice(), [(seq, Outcome::Applied { .. })] if *seq == sb)
        );
    } else {
        assert!(run_block(&mut ai, 64, 64).is_empty());
        assert_eq!(owner.state(), PublicationState::Aborted);
        bi.prepare_timed(Frame(0), |_| Ok(()));
        assert!(run_block(&mut bi, 64, 64).is_empty());
        assert_eq!(
            outcomes(&mut a),
            [(sa, Outcome::Rejected(Rejection::Aborted))]
        );
        assert_eq!(
            outcomes(&mut b),
            [(sb, Outcome::Rejected(Rejection::Aborted))]
        );
    }
}

#[kithara::test]
fn a_refusal_aborts_the_other_prepared_lane_without_touching_its_basis() {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two unique votes");
    let (mut a, mut ai) = pair(2, 1);
    let (mut b, mut bi) = pair(1, 0);
    let sa = a
        .propose(Frame(64), batch(7, &[(Slot(0), None)]), first)
        .expect("first proposal");
    let sb = b
        .propose(Frame(64), batch(8, &[]), second)
        .expect("second proposal");
    ai.prepare_timed(Frame(0), |_| Ok(()));
    bi.prepare_timed(Frame(0), |_| Err("cannot prepare"));
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    ai.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut a),
        [(sa, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(
        outcomes(&mut b),
        [(sb, Outcome::Rejected(Rejection::Refused("cannot prepare")))]
    );
    let next = send(&mut a, When::At(Frame(128)), batch(9, &[(Slot(0), None)]));
    assert_eq!(run_block(&mut ai, 128, 1), [(0, 9)]);
    assert_eq!(
        outcomes(&mut a),
        [(
            next,
            Outcome::Applied {
                at: Frame(128),
                data: ()
            }
        )]
    );
}

#[kithara::test]
#[case::existing_future(false)]
#[case::arriving_before_acceptance(true)]
fn a_candidate_preserves_a_conflicting_old_future(#[case] prepare_first: bool) {
    let (mut owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(2, 0);
    let candidate = sender
        .propose(Frame(64), batch(7, &[]), participants.pop().expect("vote"))
        .expect("proposal");
    if prepare_first {
        inbox.prepare_timed(Frame(0), |_| Ok(()));
    }
    let old = send(&mut sender, When::At(Frame(128)), batch(9, &[]));
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    assert_eq!(
        outcomes(&mut sender),
        [(candidate, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(run_block(&mut inbox, 128, 1), [(0, 9)]);
    assert_eq!(
        outcomes(&mut sender),
        [(
            old,
            Outcome::Applied {
                at: Frame(128),
                data: ()
            }
        )]
    );
}

#[kithara::test]
#[case::late(65, false)]
#[case::closed(0, true)]
fn invalid_time_or_closed_participant_aborts_every_vote(#[case] start: u64, #[case] close: bool) {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two votes");
    let (mut a, mut ai) = pair(1, 0);
    let (mut b, mut bi) = pair(1, 0);
    let sa = a
        .propose(Frame(64), batch(7, &[]), first)
        .expect("proposal");
    let sb = b
        .propose(Frame(64), batch(8, &[]), second)
        .expect("proposal");
    ai.prepare_timed(Frame(0), |_| Ok(()));
    if close {
        drop(bi);
    } else {
        bi.prepare_timed(Frame(start), |_| Ok(()));
    }
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    ai.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut a),
        [(sa, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(
        outcomes(&mut b),
        [(
            sb,
            Outcome::Rejected(if close {
                Rejection::Unanswered
            } else {
                Rejection::Late
            })
        )]
    );
    assert_eq!((a.available(), b.available()), (1, 1));
}

#[kithara::test]
fn owner_drop_and_send_failure_release_the_shared_decision() {
    let (owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(1, 0);
    let seq = sender
        .propose(Frame(64), batch(7, &[]), participants.pop().expect("vote"))
        .expect("proposal");
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    drop(owner);
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut sender),
        [(seq, Outcome::Rejected(Rejection::Aborted))]
    );
    let (mut owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    drop(inbox);
    assert!(matches!(
        sender.propose(Frame(64), batch(8, &[]), participants.pop().expect("vote")),
        Err(SendError::Closed(_))
    ));
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
}

#[kithara::test]
fn accepted_proposal_excludes_later_controls_until_execution() {
    let (mut owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(2, 0);
    let seq = sender
        .propose(Frame(64), batch(7, &[]), participants.pop().expect("vote"))
        .expect("proposal");
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    owner.publish().expect("accepted");
    let conflict = send(&mut sender, When::Next, batch(8, &[]));
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut sender),
        [(conflict, Outcome::Rejected(Rejection::Aborted))]
    );
    assert!(run_block(&mut inbox, 0, 64).is_empty());
    assert_eq!(run_block(&mut inbox, 64, 1), [(0, 7)]);
    assert_eq!(
        outcomes(&mut sender),
        [(
            seq,
            Outcome::Applied {
                at: Frame(64),
                data: ()
            }
        )]
    );
}

#[kithara::test]
fn a_stale_proposal_aborts_without_shifting_the_recorded_basis() {
    let (mut owner, mut participants) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(1, 1);
    let original = send(&mut sender, When::Next, batch(1, &[(Slot(0), None)]));
    assert_eq!(run_block(&mut inbox, 0, 1), [(0, 1)]);
    assert_eq!(outcomes(&mut sender).len(), 1);
    let seq = sender
        .propose(
            Frame(64),
            batch(2, &[(Slot(0), None)]),
            participants.pop().expect("vote"),
        )
        .expect("proposal");
    inbox.prepare_timed(Frame(0), |_| {
        panic!("stale basis is rejected before domain validation")
    });
    assert_eq!(
        outcomes(&mut sender),
        [(seq, Outcome::Rejected(Rejection::Stale))]
    );
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    send(
        &mut sender,
        When::Next,
        batch(3, &[(Slot(0), Some(original))]),
    );
    assert_eq!(run_block(&mut inbox, 0, 1), [(0, 3)]);
}

#[kithara::test]
fn a_full_second_channel_aborts_the_first_prepared_vote() {
    let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
    let [first, second] = participants.try_into().expect("two votes");
    let (mut a, mut ai) = pair(1, 0);
    let (mut b, mut bi) = pair(1, 0);
    let seq = a.propose(Frame(64), batch(7, &[]), first).expect("first");
    ai.prepare_timed(Frame(0), |_| Ok(()));
    send(&mut b, When::Next, batch(8, &[]));
    assert!(matches!(
        b.propose(Frame(64), batch(9, &[]), second),
        Err(SendError::Full(_))
    ));
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    ai.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut a),
        [(seq, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(run_block(&mut bi, 0, 1), [(0, 8)]);
    assert_eq!(outcomes(&mut b).len(), 1);
    assert_eq!((a.available(), b.available()), (1, 1));
}

#[kithara::test]
#[case::abort(false)]
#[case::expire(true)]
fn published_front_does_not_hide_other_proposals(#[case] expire: bool) {
    let (mut owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let mut vote = votes.pop().expect("vote");
    vote.prepare();
    owner.publish().expect("published head");
    let (mut sender, mut inbox) = pair(3, 0);
    let first = sender
        .propose(Frame(32), batch(1, &[]), vote)
        .expect("first");
    let mut others = Vec::new();
    for frame in [64, 128] {
        let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
        let mut vote = votes.pop().expect("vote");
        vote.prepare();
        let seq = sender
            .propose(Frame(frame), batch(2, &[]), vote)
            .expect("other");
        others.push((owner, seq));
    }
    inbox.drain();
    if expire {
        assert!(inbox.expire_proposals(Frame(0), 200));
        assert!(
            !inbox.expire_proposals(Frame(0), 200),
            "published head needs no repeated replan"
        );
    } else {
        inbox.abort_proposals();
    }
    assert!(
        others
            .iter()
            .all(|(owner, _)| owner.state() == PublicationState::Aborted)
    );
    let receipts = outcomes(&mut sender);
    assert_eq!(receipts.len(), 2);
    assert!(
        others
            .iter()
            .all(|(_, seq)| receipts.contains(&(*seq, Outcome::Rejected(Rejection::Aborted))))
    );
    assert_eq!(run_block(&mut inbox, 32, 1), [(0, 1)]);
    assert_eq!(
        outcomes(&mut sender),
        [(
            first,
            Outcome::Applied {
                at: Frame(32),
                data: ()
            }
        )]
    );
    assert_eq!(sender.available(), 3);
}

#[kithara::test]
fn a_committed_batch_is_not_rejected_by_a_published_proposal() {
    let (mut owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(3, 1);
    let proposal = sender
        .propose(
            Frame(128),
            batch(1, &[(Slot(0), None)]),
            votes.pop().expect("vote"),
        )
        .expect("proposal");
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    owner.publish().expect("accepted");
    let earlier = send(&mut sender, When::Next, batch(2, &[(Slot(0), None)]));
    inbox.drain();
    assert_eq!(
        inbox.next_due(Frame(0), 1).expect("earlier due").commit(),
        earlier
    );
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut sender),
        [(proposal, Outcome::Rejected(Rejection::Stale))]
    );
    assert!(
        inbox.complete(earlier, ()),
        "committed custody remains until completion"
    );
    assert_eq!(
        outcomes(&mut sender),
        [(
            earlier,
            Outcome::Applied {
                at: Frame(0),
                data: ()
            }
        )]
    );
    assert_eq!(sender.basis(Slot(0), When::Next), Some(earlier));
    send(
        &mut sender,
        When::Next,
        batch(3, &[(Slot(0), Some(earlier))]),
    );
    assert_eq!(run_block(&mut inbox, 0, 1), [(0, 3)]);
    assert_eq!(outcomes(&mut sender).len(), 1);
}

#[kithara::test]
fn unaccepted_proposal_preserves_the_senders_accepted_future() {
    let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(3, 1);
    let old = send(
        &mut sender,
        When::At(Frame(128)),
        batch(1, &[(Slot(0), None)]),
    );
    let candidate = sender
        .propose(
            Frame(64),
            batch(2, &[(Slot(0), None)]),
            votes.pop().expect("vote"),
        )
        .expect("candidate");
    assert_eq!(sender.basis(Slot(0), When::At(Frame(64))), None);
    assert_eq!(sender.basis(Slot(0), When::At(Frame(128))), Some(old));
    assert_eq!(sender.current_pending().collect::<Vec<_>>(), vec![old]);
    drop(owner);
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(
        outcomes(&mut sender),
        [(candidate, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(run_block(&mut inbox, 128, 1), [(0, 1)]);
    assert_eq!(outcomes(&mut sender).len(), 1);
    assert_eq!(sender.available(), 3);
}

#[kithara::test]
fn sender_basis_changes_at_publication_instead_of_the_ready_vote() {
    let (mut owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(1, 1);
    let seq = sender
        .propose(
            Frame(64),
            batch(2, &[(Slot(0), None)]),
            votes.pop().expect("vote"),
        )
        .expect("candidate");
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.state(), PublicationState::Ready);
    assert_eq!(sender.basis(Slot(0), When::At(Frame(64))), None);
    assert!(sender.current_pending().next().is_none());
    owner.publish().expect("one acceptance");
    assert_eq!(sender.basis(Slot(0), When::At(Frame(64))), Some(seq));
    assert_eq!(sender.current_pending().collect::<Vec<_>>(), vec![seq]);
    assert_eq!(run_block(&mut inbox, 64, 1), [(0, 2)]);
    assert_eq!(outcomes(&mut sender).len(), 1);
    assert_eq!(sender.basis(Slot(0), When::Next), Some(seq));
    assert_eq!(sender.available(), 1);
}

#[kithara::test]
fn a_decision_notification_wakes_an_executor_with_no_new_batch() {
    let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
    let (mut sender, mut inbox) = pair(1, 0);
    let (wake, wakes) = waker();
    let mut cx = Context::from_waker(&wake);
    assert_eq!(inbox.poll_drain(&mut cx), Poll::Pending);
    let seq = sender
        .propose(Frame(64), batch(7, &[]), votes.pop().expect("vote"))
        .expect("proposal");
    assert_eq!(wakes.count(), 1);
    assert_eq!(inbox.poll_drain(&mut cx), Poll::Ready(()));
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(owner.state(), PublicationState::Ready);
    let timed = inbox
        .next_timed()
        .expect("prepared proposal stays scheduled");
    assert_eq!(timed.at(), Frame(64));
    assert_eq!(timed.commands(), &[7]);
    assert!(!timed.published());
    assert_eq!(inbox.poll_drain(&mut cx), Poll::Ready(()));
    assert!(outcomes(&mut sender).is_empty());
    assert_eq!(sender.available(), 0);
    let before = wakes.count();
    drop(owner);
    assert_eq!(wakes.count(), before);
    sender.notify();
    assert_eq!(wakes.count(), before + 1);
    assert_eq!(sender.available(), 0);
    inbox.prepare_timed(Frame(0), |_| {
        panic!("an aborted proposal is not validated again")
    });
    assert_eq!(
        outcomes(&mut sender),
        [(seq, Outcome::Rejected(Rejection::Aborted))]
    );
    assert_eq!(sender.available(), 1);
    assert!(outcomes(&mut sender).is_empty());
    assert!(run_block(&mut inbox, 64, 1).is_empty());
    assert_eq!(inbox.poll_drain(&mut cx), Poll::Pending);
}

#[derive(Debug)]
enum Independent {}

impl Protocol for Independent {
    type Applied = ();
    type Clock = Frame;
    type Command = u32;
    type Refusal = &'static str;
    type Target = Slot;

    fn conflicts(
        _proposal: (Seq, When<Frame>, &Batch<Self>),
        _retained: (Seq, When<Frame>, &Batch<Self>),
    ) -> bool {
        false
    }

    fn frames_since(at: Frame, start: Frame) -> Option<u64> {
        at.0.checked_sub(start.0)
    }
}

#[kithara::test]
#[case::dependent(0, 128, true, true)]
#[case::same_frame(0, 64, true, true)]
#[case::failed_predecessor(0, 128, true, false)]
#[case::unpublished_predecessor(0, 128, false, false)]
#[case::later_predecessor(0, 32, true, false)]
#[case::late_predecessor(96, 128, true, false)]
fn preparation_projects_only_published_predecessors_and_execution_rechecks_the_basis(
    #[case] start: u64,
    #[case] at: u64,
    #[case] publish_first: bool,
    #[case] apply_first: bool,
) {
    let (mut sender, mut inbox) =
        channel::<Independent>(ChannelConfig::builder().targets(2).build());
    let batch = |basis| Batch {
        basis,
        commands: vec![1],
    };
    let (mut first, mut votes) = Publication::new(NonZeroUsize::MIN);
    let a = sender
        .propose(
            Frame(64),
            batch(vec![(Slot(0), None), (Slot(1), None)]),
            votes.pop().expect("first vote"),
        )
        .expect("first proposal");
    inbox.prepare_timed(Frame(0), |_| Ok(()));
    assert_eq!(first.state(), PublicationState::Ready);
    if publish_first {
        first.publish().expect("first publication");
    }
    let (mut second, mut votes) = Publication::new(NonZeroUsize::MIN);
    let b = sender
        .propose(
            Frame(at),
            batch(vec![(Slot(0), Some(a)), (Slot(1), Some(a))]),
            votes.pop().expect("second vote"),
        )
        .expect("dependent proposal");
    inbox.prepare_timed(Frame(start), |_| Ok(()));
    if !publish_first || at < 64 || start > 64 {
        assert_eq!(second.state(), PublicationState::Aborted);
        assert!(sender.receipts().any(|receipt| receipt.seq() == b
            && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale))));
        return;
    }
    assert_eq!(second.state(), PublicationState::Ready);
    second.publish().expect("dependent publication");
    let due = inbox.next_due(Frame(64), 1).expect("first due");
    assert_eq!(due.seq(), a);
    if apply_first {
        due.apply(());
    } else {
        due.refuse("source failed");
    }
    let due = inbox.next_due(Frame(at), 1);
    if apply_first {
        let due = due.expect("dependent due");
        assert_eq!(due.seq(), b);
        due.apply(());
        let outcomes: Vec<_> = sender
            .receipts()
            .map(|receipt| {
                (
                    receipt.seq(),
                    matches!(receipt.outcome(), Outcome::Applied { .. }),
                )
            })
            .collect();
        assert_eq!(outcomes, [(a, true), (b, true)]);
    } else {
        assert!(due.is_none());
        assert!(sender.receipts().any(|receipt| receipt.seq() == b
            && matches!(receipt.outcome(), Outcome::Rejected(Rejection::Stale))));
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use kithara_platform::thread;

    use super::*;

    #[kithara::test]
    fn publication_racing_worker_expiry_never_splits_two_inboxes() {
        let (mut owner, participants) = Publication::new(NonZeroUsize::new(2).expect("two lanes"));
        let [first, second] = participants.try_into().expect("two votes");
        let (mut a, mut ai) = pair(1, 0);
        let (mut b, mut bi) = pair(1, 0);
        a.propose(Frame(64), batch(7, &[]), first).expect("first");
        b.propose(Frame(64), batch(8, &[]), second).expect("second");
        ai.prepare_timed(Frame(0), |_| Ok(()));
        bi.prepare_timed(Frame(0), |_| Ok(()));
        let worker = thread::spawn(move || run_block(&mut ai, 64, 1));
        let published = owner.publish().is_ok();
        let first = worker
            .join()
            .expect("worker completes independently of the owner");
        let second = run_block(&mut bi, 64, 1);
        assert_eq!(first, if published { vec![(0, 7)] } else { Vec::new() });
        assert_eq!(second, if published { vec![(0, 8)] } else { Vec::new() });
        assert_eq!(outcomes(&mut a).len(), 1);
        assert_eq!(outcomes(&mut b).len(), 1);
        assert_eq!((a.available(), b.available()), (1, 1));
    }

    #[kithara::test]
    #[case::ready(false)]
    #[case::aborted(true)]
    fn readiness_registration_racing_a_vote_keeps_a_wake(#[case] abort: bool) {
        let (owner, mut votes) = Publication::new(NonZeroUsize::MIN);
        let mut vote = votes.pop().expect("vote");
        let consumer = thread::spawn(move || {
            let (wake, wakes) = waker();
            let result = owner.poll_ready(&mut Context::from_waker(&wake));
            (owner, result, wakes)
        });
        if abort {
            vote.abort();
        } else {
            vote.prepare();
        }
        let (owner, result, wakes) = consumer.join().expect("poll completed");
        let terminal = if abort {
            PublicationState::Aborted
        } else {
            PublicationState::Ready
        };
        assert_eq!(owner.state(), terminal);
        if result.is_pending() {
            assert!(wakes.count() > 0, "pending registration must be woken");
        } else {
            assert_eq!(result, Poll::Ready(terminal));
        }
    }
}
