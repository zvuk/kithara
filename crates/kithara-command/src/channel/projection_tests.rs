use kithara_test_utils::kithara;

use super::Slot;
use crate::{
    Batch, ChannelConfig, Outcome, Protocol, Publication, PublicationState, Rejection, Seq, When,
    channel,
};

#[derive(Debug)]
struct Held;

impl Protocol for Held {
    type Applied = ();
    type Clock = u64;
    type Command = u64;
    type Refusal = ();
    type Target = Slot;

    fn conflicts(_: (Seq, When<u64>, &Batch<Self>), _: (Seq, When<u64>, &Batch<Self>)) -> bool {
        false
    }
    fn frames_since(at: u64, start: u64) -> Option<u64> {
        at.checked_sub(start)
    }
    fn projection_when(dispatch: When<u64>, commands: &[u64]) -> When<u64> {
        commands.first().map_or(dispatch, |&at| When::At(at))
    }
}

#[kithara::test]
#[case::enters(false, true)]
#[case::parked(true, true)]
#[case::scheduled(true, false)]
fn held_entry_orders_dependencies(#[case] intervene: bool, #[case] parked: bool) {
    let (mut sender, mut inbox) = channel::<Held>(ChannelConfig::builder().targets(1).build());
    let make = |entry| Batch {
        basis: vec![(Slot(0), None)],
        commands: vec![entry],
    };
    let held = sender.send(When::At(5), make(10)).unwrap();
    assert_eq!(sender.basis(Slot(0), When::At(7)), None);
    assert_eq!(sender.basis(Slot(0), When::At(10)), Some(held));
    inbox.drain();
    if parked {
        let mut due = inbox.next_due(5, 1).unwrap();
        due.commands_mut().clear();
        assert_eq!(due.defer(), held);
    }
    let other = if intervene {
        let seq = sender.send(When::At(7), make(7)).unwrap();
        assert_eq!(sender.basis(Slot(0), When::At(10)), Some(seq));
        let (proposal, mut votes) = Publication::new(std::num::NonZeroUsize::MIN);
        sender
            .propose(
                12,
                Batch {
                    basis: vec![(Slot(0), Some(seq))],
                    commands: vec![12],
                },
                votes.pop().unwrap(),
            )
            .unwrap();
        inbox.drain();
        inbox.prepare_timed(if parked { 5 } else { 0 }, |_| Ok(()));
        assert_eq!(proposal.state(), PublicationState::Ready);
        if !parked {
            assert_eq!(inbox.next_due(5, 1).unwrap().defer(), held);
        }
        inbox.next_due(7, 1).unwrap().apply(());
        assert!(inbox.resume(held, 10, 10).is_none());
        Some(seq)
    } else {
        inbox.resume(held, 10, 10).unwrap().apply(());
        None
    };
    let replies: Vec<_> = sender
        .receipts()
        .map(|reply| {
            let seq = reply.seq();
            let (outcome, _): (Outcome<Held>, Batch<Held>) = reply.into();
            (seq, outcome)
        })
        .collect();
    if let Some(other) = other {
        assert_eq!(replies.len(), 2);
        assert!(
            replies.iter().any(|(seq, outcome)| *seq == held
                && matches!(outcome, Outcome::Rejected(Rejection::Stale)))
        );
        assert!(replies.iter().any(
            |(seq, outcome)| *seq == other && matches!(outcome, Outcome::Applied { at: 7, .. })
        ));
    } else {
        assert!(
            matches!(replies.as_slice(), [(seq, Outcome::Applied { at: 10, .. })] if *seq == held)
        );
    }
}

#[kithara::test]
fn scoped_sender_projects_the_entry_frame() {
    use crate::{Port, ScopedConfig, scoped_channel};
    let (mut sender, _inbox) = scoped_channel::<Held, Held>(
        ScopedConfig::builder()
            .scope(ChannelConfig::builder().targets(1).build())
            .build(),
    );
    let scope = sender.open(1).unwrap();
    let seq = sender
        .scope(scope)
        .unwrap()
        .send(
            When::At(5),
            Batch {
                basis: vec![(Slot(0), None)],
                commands: vec![10],
            },
        )
        .unwrap();
    let port = sender.scope(scope).unwrap();
    assert_eq!(port.basis(Slot(0), When::At(7)), None);
    assert_eq!(port.basis(Slot(0), When::At(10)), Some(seq));
}
