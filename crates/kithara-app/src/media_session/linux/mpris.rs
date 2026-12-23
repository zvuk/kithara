use std::collections::HashMap;

use kithara::platform::{time::Instant, tokio::sync::mpsc::UnboundedSender};
use num_traits::cast::AsPrimitive;
use zbus::{
    ObjectPath, Variant,
    fdo::{self, Error},
    object_server::SignalEmitter,
};

use super::{
    super::bridge::{MediaRemoteEvent, PlaybackStatus, ProjectedMediaState, TrackKey},
    format_track_id, parse_track_id,
};
use crate::{deck::TempoPercent, engine::DeckCmd};

mod consts {
    pub(super) const USEC_PER_SEC: f64 = 1_000_000.0;
}

pub(super) struct MprisRoot;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl MprisRoot {
    #[zbus(property(emits_changed_signal = "const"))]
    fn can_quit(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_raise(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn desktop_entry(&self) -> &'static str {
        let _ = self;
        "kithara"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn has_track_list(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn identity(&self) -> &'static str {
        let _ = self;
        "Kithara"
    }
}

pub(super) struct MprisPlayer {
    pub(super) position_us: i64,
    last_updated: Instant,
    album: Option<String>,
    art_url: Option<String>,
    artist: Option<String>,
    duration_us: Option<i64>,
    playback_status: String,
    title: String,
    track_id: String,
    remote: UnboundedSender<MediaRemoteEvent>,
    track_key: Option<TrackKey>,
    rate: f64,
    seek_seq: u64,
}

impl MprisPlayer {
    const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

    pub(super) fn new(remote: UnboundedSender<MediaRemoteEvent>) -> Self {
        Self {
            position_us: 0,
            last_updated: Instant::now(),
            album: None,
            art_url: None,
            artist: None,
            duration_us: None,
            playback_status: "Stopped".to_owned(),
            title: String::new(),
            track_id: Self::NO_TRACK.to_owned(),
            remote,
            track_key: None,
            rate: 1.0,
            seek_seq: 0,
        }
    }

    fn current_position_us(&self) -> i64 {
        let pos = if self.playback_status == "Playing" && self.rate > 0.0 {
            let dt = self.last_updated.elapsed().as_secs_f64();
            secs_to_us(dt.mul_add(self.rate, us_to_secs(self.position_us)))
        } else {
            self.position_us
        };
        self.duration_us.map_or(pos, |dur| pos.min(dur)).max(0)
    }

    fn dispatch(&self, event: MediaRemoteEvent) -> fdo::Result<()> {
        self.remote
            .send(event)
            .map_err(|_| Error::Failed("media session closed".to_owned()))
    }

    pub(super) async fn emit_cap_changes(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.can_play_changed(emitter).await?;
        self.can_pause_changed(emitter).await?;
        self.can_seek_changed(emitter).await?;
        self.can_go_next_changed(emitter).await?;
        self.can_go_previous_changed(emitter).await
    }

    pub(super) fn replace(
        &mut self,
        state: ProjectedMediaState,
        art_url: Option<String>,
    ) -> (bool, bool, bool, bool, bool) {
        const POSITION_JUMP_US: u64 = 1_500_000;
        let now = Instant::now();
        let next_status = match state.status {
            PlaybackStatus::Playing => "Playing",
            PlaybackStatus::Paused | PlaybackStatus::Waiting => "Paused",
            PlaybackStatus::Stopped => "Stopped",
        }
        .to_owned();
        let next_rate = if state.rate.is_finite() && state.rate > 0.0 {
            state.rate
        } else {
            self.rate
        };
        let next_position = secs_to_us(state.position_secs);
        let expected_us = self.current_position_us();
        let next_track = state.track_key.map_or_else(
            || Self::NO_TRACK.to_owned(),
            |(_, queue_rev, idx)| format_track_id(queue_rev, idx),
        );
        let next_has_track = state.track_key.is_some();
        let next_duration = state.metadata.duration_secs.map(secs_to_us);
        let changes = (
            self.playback_status != next_status,
            self.track_id != next_track
                || self.title != state.metadata.title
                || self.artist != state.metadata.artist
                || self.album != state.metadata.album
                || self.duration_us != next_duration
                || self.art_url != art_url,
            (self.rate - next_rate).abs() > f64::EPSILON,
            self.track_key.is_some() != next_has_track,
            self.seek_seq != state.seek_seq
                || self.track_id != next_track
                || next_position.abs_diff(expected_us) > POSITION_JUMP_US,
        );
        self.playback_status = next_status;
        self.rate = next_rate;
        self.position_us = next_position;
        self.track_id = next_track;
        self.title = state.metadata.title;
        self.artist = state.metadata.artist;
        self.album = state.metadata.album;
        self.duration_us = next_duration;
        self.art_url = art_url;
        self.seek_seq = state.seek_seq;
        self.track_key = state.track_key;
        self.last_updated = now;
        changes
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MprisPlayer {
    #[zbus(property(emits_changed_signal = "false"))]
    fn can_control(&self) -> bool {
        let _ = self.track_key;
        true
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.track_key.is_some()
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.track_key.is_some()
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.track_key.is_some()
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.track_key.is_some()
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.track_key.is_some()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn minimum_rate(&self) -> f64 {
        let _ = self;
        f64::from(TempoPercent::MIN.speed())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn maximum_rate(&self) -> f64 {
        let _ = self;
        f64::from(TempoPercent::MAX.speed())
    }

    #[zbus(property)]
    fn metadata(&self) -> fdo::Result<HashMap<String, Variant<'_>>> {
        metadata_map(self)
    }

    fn next(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::Next))
    }

    fn pause(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::Pause))
    }

    fn play(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::Play))
    }

    fn play_pause(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::TogglePlay))
    }

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        &self.playback_status
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.current_position_us()
    }

    fn previous(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::Prev))
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.rate
    }

    fn seek(&self, offset_us: i64) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Seek {
            anchor: None,
            seconds: us_to_secs(offset_us),
        })
    }

    #[zbus(signal)]
    pub(super) async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    fn set_position(&self, track_id: ObjectPath<'_>, position_us: i64) -> fdo::Result<()> {
        if position_us < 0
            || self
                .duration_us
                .is_some_and(|duration| position_us > duration)
        {
            return Ok(());
        }
        let Some((deck_tag, _, _)) = self.track_key else {
            return Ok(());
        };
        let Some((queue_rev, idx)) = parse_track_id(track_id.into_owned().as_str()) else {
            return Ok(());
        };
        self.dispatch(MediaRemoteEvent::Seek {
            anchor: Some((deck_tag, queue_rev, idx)),
            seconds: us_to_secs(position_us),
        })
    }

    fn stop(&self) -> fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Deck(DeckCmd::Stop))
    }
}

fn metadata_map(p: &MprisPlayer) -> fdo::Result<HashMap<String, Variant<'_>>> {
    let track_id = ObjectPath::try_from(p.track_id.as_str())
        .map_err(|e| Error::Failed(format!("invalid mpris track id: {e}")))?;
    let mut metadata = HashMap::from([("mpris:trackid".to_owned(), Variant::from(track_id))]);
    for (k, v) in [
        (!p.title.is_empty()).then(|| ("xesam:title", Variant::from(p.title.as_str()))),
        p.artist
            .as_deref()
            .map(|a| ("xesam:artist", Variant::from(vec![a]))),
        p.album
            .as_deref()
            .map(|a| ("xesam:album", Variant::from(a))),
        p.duration_us.map(|d| ("mpris:length", Variant::from(d))),
        p.art_url
            .as_deref()
            .map(|u| ("mpris:artUrl", Variant::from(u))),
    ]
    .into_iter()
    .flatten()
    {
        metadata.insert(k.to_owned(), v);
    }
    Ok(metadata)
}

fn secs_to_us(secs: f64) -> i64 {
    if secs.is_finite() {
        (secs * consts::USEC_PER_SEC).round().as_()
    } else {
        0
    }
}

fn us_to_secs(us: i64) -> f64 {
    let us: f64 = us.as_();
    us / consts::USEC_PER_SEC
}

#[cfg(test)]
#[path = "contract.rs"]
mod tests;
