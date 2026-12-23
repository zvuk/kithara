use super::{DeckSnapshot, TrackId};

#[derive(Default)]
pub(super) struct MediaSeq;

pub(super) fn attach(_: &MediaSeq, _: &mut DeckSnapshot) {}

pub(super) fn is_stopped(_: &MediaSeq, _: Option<TrackId>) -> bool {
    false
}

pub(super) fn clear_stop(_: &mut MediaSeq) {}

pub(super) fn bump_queue_rev(_: &mut MediaSeq) {}

pub(super) fn bump_seek_seq(_: &mut MediaSeq) {}
