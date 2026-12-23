use super::{DeckSnapshot, TrackId};

#[derive(Default)]
pub(super) struct MediaSeq {
    pub(super) queue_rev: u64,
    pub(super) seek_seq: u64,
    pub(super) stopped_track: Option<TrackId>,
}

pub(super) fn attach(seq: &MediaSeq, snap: &mut DeckSnapshot) {
    snap.media.queue_rev = seq.queue_rev;
    snap.media.seek_seq = seq.seek_seq;
    snap.media.stopped = is_stopped(
        seq,
        snap.current_track_index
            .and_then(|index| snap.tracks.get(index))
            .map(|track| track.id),
    );
}

pub(super) fn is_stopped(seq: &MediaSeq, track: Option<TrackId>) -> bool {
    seq.stopped_track.is_some() && seq.stopped_track == track
}

pub(super) fn clear_stop(seq: &mut MediaSeq) {
    seq.stopped_track = None;
}

pub(super) fn bump_queue_rev(seq: &mut MediaSeq) {
    clear_stop(seq);
    seq.queue_rev = seq.queue_rev.wrapping_add(1);
}

pub(super) fn bump_seek_seq(seq: &mut MediaSeq) {
    seq.seek_seq = seq.seek_seq.wrapping_add(1);
}
