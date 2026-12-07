use kithara_play::Bound;

use super::*;
use crate::{
    AdvanceReason,
    CrossfadeLength::Seconds,
    CrossfadeSettings, QueueSettingsChange, Transition,
    mock::fixture_uri,
    queue::{state::tests::wait_for_queue_event, types::TargetBound},
};

#[kithara::test(tokio)]
async fn select_unknown_id_errors(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let err = with_outbox(&mut queue, &mut rig, |queue, out| {
        let output = *out.pass().expect("host pass").output;
        queue.apply_command(
            QueueCommand::Select {
                id: TrackId::allocate(),
                transition: Transition::None,
            },
            Some(&output),
            out,
        )
    })
    .expect_err("unknown id should error");
    assert!(matches!(err, QueueError::UnknownTrackId(_)));
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn select_pending_track_stashes_pending_select(#[by_ref] worker_owner: &WorkerOwner) {
    let (queue, id, _, fixture_deck, fixture_directory) = pending_selection(&worker_owner.0);
    match queue.target {
        Some(pending) => {
            assert_eq!(pending.to, id);
            assert_eq!(pending.settings.duration, Seconds(0.0));
        }
        None => panic!("BUG: select stashes pending entry"),
    }
    drop((queue, fixture_deck));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn selection_before_the_first_clock_keeps_the_requested_target(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, mut rig, directory) = empty_queue(&worker_owner.0);
    queue.clock = None;
    let source = fixture_uri(directory.path(), "entry.wav");
    let first = TrackId::allocate();
    let selected = TrackId::allocate();
    let output = mock::output(None).get();
    {
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher);
        assert!(out.pass().is_none());
        for id in [first, selected] {
            queue
                .apply_command(
                    QueueCommand::Append {
                        position: kithara_play::Position::ZERO,
                        id,
                        source: TrackSource::Uri(source.clone()),
                    },
                    Some(&output),
                    &mut out,
                )
                .expect("append before the first clock");
        }
        queue
            .apply_command(
                QueueCommand::Select {
                    id: selected,
                    transition: Transition::None,
                },
                Some(&output),
                &mut out,
            )
            .expect("selection waits for the first clock");
        let target = queue.target.expect("retained selection");
        assert_eq!(target.to, selected);
        assert_eq!(target.bound, None);
        assert_eq!(queue.transition_loaded(&mut out).unwrap(), None);
        assert_eq!(queue.current, None);
    }
    tick_fixture(&mut queue, &mut rig);
    assert_eq!(
        queue.target.expect("selection after the first pass").bound,
        Some(TargetBound::Flexible(Bound::AtOrAfter(SessionFrame::new(
            128
        ))))
    );
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.current, Some(selected));
    assert!(queue.clock.is_some());
    drop((queue, rig));
    directory.finish().await;
}

#[kithara::test(tokio)]
async fn advance_to_next_on_empty_emits_queue_ended(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let mut rx = queue.subscribe::<QueueEvent>();
    assert!(
        with_outbox(&mut queue, &mut rig, |queue, out| {
            let output = *out.pass().expect("host pass").output;
            queue.next_target(
                Transition::Crossfade,
                AdvanceReason::NaturalEof,
                When::Next,
                true,
                Some(&output),
                out,
            )
        })
        .expect("BUG: open queue advance must be admitted")
        .is_none()
    );
    tick_fixture(&mut queue, &mut rig);
    let saw_ended =
        wait_for_queue_event(&mut rx, |ev| matches!(ev, QueueEvent::QueueEnded), 200).await;
    assert!(saw_ended);
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn manual_next_at_exhaustion_does_not_emit_queue_ended(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let mut rx = queue.subscribe::<QueueEvent>();
    assert_eq!(
        with_outbox(&mut queue, &mut rig, |queue, out| {
            Player::apply(
                queue,
                QueueCommand::Next {
                    transition: Transition::None,
                    at: When::Next,
                },
                out,
            )
        })
        .expect("manual next"),
        None
    );
    assert!(!wait_for_queue_event(&mut rx, |ev| matches!(ev, QueueEvent::QueueEnded), 50).await);
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn advance_to_next_cycles_then_emits_queue_ended(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::apply(
            queue,
            QueueCommand::Select {
                id: second,
                transition: Transition::None,
            },
            out,
        )
    })
    .expect("select last track");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    queue.current = Some(second);
    let mut rx = queue.subscribe::<QueueEvent>();
    assert!(
        with_outbox(&mut queue, &mut rig, |queue, out| {
            let output = *out.pass().expect("host pass").output;
            queue.next_target(
                Transition::Crossfade,
                AdvanceReason::NaturalEof,
                When::Next,
                true,
                Some(&output),
                out,
            )
        })
        .expect("BUG: open queue advance must be admitted")
        .is_none()
    );
    tick_fixture(&mut queue, &mut rig);
    let saw_ended =
        wait_for_queue_event(&mut rx, |ev| matches!(ev, QueueEvent::QueueEnded), 400).await;
    assert!(saw_ended, "QueueEnded should be broadcast at end-of-queue");
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn admitted_pending_successor_becomes_navigation_authority(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, second, mut rig, fixture_directory) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    queue.current = Some(first);
    queue.tracks.set_status(first, TrackStatus::Consumed);
    queue.tracks.set_status(second, TrackStatus::Pending);
    with_outbox(&mut queue, &mut rig, |queue, out| {
        let output = *out.pass().expect("host pass").output;
        queue.next_target(
            Transition::Crossfade,
            AdvanceReason::NaturalEof,
            When::Next,
            true,
            Some(&output),
            out,
        )
    })
    .expect("BUG: open queue advance must be admitted");
    assert_eq!(queue.target.map(|pending| pending.to), Some(second));
    assert_eq!(
        queue.navigation_cursor(),
        Some(second),
        "admitted automatic successor must remain authoritative while loading"
    );
    let pending = queue
        .target
        .expect("successor selection must remain pending");
    assert_eq!(pending.playing, true);
    assert_eq!(pending.reason, AdvanceReason::NaturalEof);
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn pending_override_latches_profile_without_mutating_default(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    let id = TrackId::allocate();
    let configured = CrossfadeSettings::new(
        Seconds(2.0),
        kithara_play::CrossfadeCurve::EqualPower,
        1.0,
        0.5,
    )
    .expect("valid settings");
    let override_settings = CrossfadeSettings::new(
        Seconds(4.0),
        kithara_play::CrossfadeCurve::Linear,
        0.25,
        0.3,
    )
    .expect("valid settings");
    with_outbox(&mut queue, &mut rig, |queue, out| {
        Player::apply(
            queue,
            QueueCommand::Append {
                position: kithara_play::Position::ZERO,
                id,
                source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            },
            out,
        )
        .expect("append fixture");
        Player::apply(
            queue,
            QueueCommand::ConfigureQueue(QueueSettingsChange::Crossfade(configured), When::Next),
            out,
        )
        .expect("valid settings");
        Player::apply(
            queue,
            QueueCommand::Select {
                id,
                transition: Transition::CrossfadeWith {
                    settings: override_settings,
                },
            },
            out,
        )
        .expect("pending selection admitted");
        Player::apply(
            queue,
            QueueCommand::ConfigureQueue(
                QueueSettingsChange::Crossfade(CrossfadeSettings::default()),
                When::Next,
            ),
            out,
        )
        .expect("valid settings");
    });
    let pending = queue.target.expect("selection must remain pending");
    assert_eq!(pending.settings, override_settings);
    assert_eq!(
        queue.control().crossfade_settings(),
        CrossfadeSettings::default()
    );
    drop((queue, rig));
    dir.finish().await;
}
