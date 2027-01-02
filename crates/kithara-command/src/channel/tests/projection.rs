use std::num::NonZeroUsize;

use kithara_test_utils::kithara;

use super::cases::{Slot, outcomes};
use crate::{
    Batch, ChannelConfig, Outcome, Port, Protocol, Publication, PublicationState, Rejection,
    ScopedConfig, Seq, When, channel, scoped_channel,
};

#[derive(Debug, Eq, PartialEq)]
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

fn entry(at: u64, basis: Option<Seq>) -> Batch<Held> {
    Batch {
        basis: vec![(Slot(0), basis)],
        commands: vec![at],
    }
}

#[kithara::test]
#[case::enters(false, true)]
#[case::parked(true, true)]
#[case::scheduled(true, false)]
fn held_entry_orders_dependencies(#[case] intervene: bool, #[case] parked: bool) {
    let (mut sender, mut inbox) = channel::<Held>(ChannelConfig::builder().targets(1).build());
    let held = sender.send(When::At(5), entry(10, None)).unwrap();
    assert_eq!(sender.basis(Slot(0), When::At(7)), None);
    assert_eq!(sender.basis(Slot(0), When::At(10)), Some(held));
    inbox.drain();
    if parked {
        let mut due = inbox.next_due(5, 1).unwrap();
        due.commands_mut().clear();
        assert_eq!(due.defer(), held);
    }
    let other = intervene.then(|| {
        let seq = sender.send(When::At(7), entry(7, None)).unwrap();
        assert_eq!(sender.basis(Slot(0), When::At(10)), Some(seq));
        seq
    });
    let (proposal, mut votes) = Publication::new(NonZeroUsize::MIN);
    let next = entry(12, other.or(Some(held)));
    sender.propose(12, next, votes.pop().unwrap()).unwrap();
    inbox.drain();
    inbox.prepare_timed(if parked { 5 } else { 0 }, |_| Ok(()));
    assert_eq!(proposal.state(), PublicationState::Ready);
    if intervene {
        if !parked {
            assert_eq!(inbox.next_due(5, 1).unwrap().defer(), held);
        }
        inbox.next_due(7, 1).unwrap().apply(());
        assert!(inbox.resume(held, 10, 10).is_none());
    } else {
        inbox.resume(held, 10, 10).unwrap().apply(());
    }
    let replies = outcomes(&mut sender);
    if let Some(other) = other {
        assert_eq!(replies.len(), 2);
        assert!(replies.contains(&(held, Outcome::Rejected(Rejection::Stale))));
        assert!(replies.contains(&(other, Outcome::Applied { at: 7, data: () })));
    } else {
        assert_eq!(replies, [(held, Outcome::Applied { at: 10, data: () })]);
    }
}

#[kithara::test]
fn scoped_sender_projects_the_entry_frame() {
    let scope_config = ChannelConfig::builder().targets(1).build();
    let config = ScopedConfig::builder().scope(scope_config).build();
    let (mut sender, _inbox) = scoped_channel::<Held, Held>(config);
    let scope = sender.open(1).unwrap();
    let mut port = sender.scope(scope).unwrap();
    let seq = port.send(When::At(5), entry(10, None)).unwrap();
    assert_eq!(port.basis(Slot(0), When::At(7)), None);
    assert_eq!(port.basis(Slot(0), When::At(10)), Some(seq));
}
