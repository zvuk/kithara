use std::collections::HashMap;

use kithara::platform::{time::Instant, tokio::sync::mpsc::UnboundedSender};
use num_traits::cast::AsPrimitive;
use zbus::{ObjectPath, Variant, object_server::SignalEmitter};

use super::{
    bridge::{MediaRemoteEvent, PlaybackStatus, ProjectedMediaState},
    linux::{format_track_id, parse_track_id},
};

mod consts {
    pub(super) const NO_TRACK: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";
    pub(super) const USEC_PER_SEC: f64 = 1_000_000.0;
    pub(super) const POSITION_JUMP_US: u64 = 1_500_000;
}

pub(super) struct MprisRoot;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl MprisRoot {
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        let _ = self;
        false
    }

    #[zbus(property)]
    fn identity(&self) -> &'static str {
        let _ = self;
        "Kithara"
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> &'static str {
        let _ = self;
        "kithara"
    }
}

pub(super) struct MprisPlayer {
    remote: UnboundedSender<MediaRemoteEvent>,
    playback_status: String,
    rate: f64,
    pub(super) position_us: i64,
    track_id: String,
    title: String,
    artist: Option<String>,
    album: Option<String>,
    duration_us: Option<i64>,
    art_url: Option<String>,
    seek_seq: u64,
    has_track: bool,
    last_updated: Instant,
}

impl MprisPlayer {
    pub(super) fn new(remote: UnboundedSender<MediaRemoteEvent>) -> Self {
        Self {
            remote,
            playback_status: "Stopped".to_owned(),
            rate: 0.0,
            position_us: 0,
            track_id: consts::NO_TRACK.to_owned(),
            title: String::new(),
            artist: None,
            album: None,
            duration_us: None,
            art_url: None,
            seek_seq: 0,
            has_track: false,
            last_updated: Instant::now(),
        }
    }

    pub(super) fn replace(
        &mut self,
        state: ProjectedMediaState,
        art_url: Option<String>,
    ) -> (bool, bool, bool, bool, bool) {
        let now = Instant::now();
        let elapsed_secs = now
            .saturating_duration_since(self.last_updated)
            .as_secs_f64();
        let next_status = match state.status {
            PlaybackStatus::Playing => "Playing",
            PlaybackStatus::Paused | PlaybackStatus::Waiting => "Paused",
            PlaybackStatus::Stopped => "Stopped",
        }
        .to_owned();
        let next_rate = if state.rate.is_finite() && state.rate > 0.0 {
            state.rate
        } else {
            0.0
        };
        let next_position = secs_to_us(state.position_secs);
        let expected_us = secs_to_us(elapsed_secs.mul_add(self.rate, us_to_secs(self.position_us)));
        let next_track = state.track_key.map_or_else(
            || consts::NO_TRACK.to_owned(),
            |(deck_tag, queue_rev, idx)| format_track_id(deck_tag, queue_rev, idx),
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
            self.has_track != next_has_track,
            self.seek_seq != state.seek_seq
                || self.track_id != next_track
                || next_position.abs_diff(expected_us) > consts::POSITION_JUMP_US,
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
        self.has_track = next_has_track;
        self.last_updated = now;
        changes
    }

    pub(super) async fn emit_cap_changes(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        self.can_play_changed(emitter).await?;
        self.can_pause_changed(emitter).await?;
        self.can_seek_changed(emitter).await?;
        self.can_go_next_changed(emitter).await?;
        self.can_go_previous_changed(emitter).await
    }

    fn dispatch(&self, event: MediaRemoteEvent) -> zbus::fdo::Result<()> {
        self.remote
            .send(event)
            .map_err(|_| zbus::fdo::Error::Failed("media session closed".to_owned()))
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
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl MprisPlayer {
    fn next(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Next)
    }

    fn previous(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Previous)
    }

    fn pause(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Pause)
    }

    fn play_pause(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::PlayPause)
    }

    fn stop(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Pause)
    }

    fn play(&self) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::Play)
    }

    fn seek(&self, offset_us: i64) -> zbus::fdo::Result<()> {
        self.dispatch(MediaRemoteEvent::SeekBy(us_to_secs(offset_us)))
    }

    fn set_position(&self, track_id: ObjectPath<'_>, position_us: i64) -> zbus::fdo::Result<()> {
        if position_us < 0 {
            return Ok(());
        }
        let Some(track_key) = parse_track_id(track_id.into_owned().as_str()) else {
            return Ok(());
        };
        self.dispatch(MediaRemoteEvent::SetPosition {
            track_key: Some(track_key),
            position_secs: us_to_secs(position_us),
        })
    }

    #[zbus(signal)]
    pub(super) async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        &self.playback_status
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        self.rate
    }

    #[zbus(property)]
    fn metadata(&self) -> zbus::fdo::Result<HashMap<String, Variant<'_>>> {
        metadata_map(self)
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.current_position_us()
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.has_track
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.has_track
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.has_track
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.has_track
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.has_track
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn can_control(&self) -> bool {
        let _ = self.has_track;
        true
    }
}

fn metadata_map(p: &MprisPlayer) -> zbus::fdo::Result<HashMap<String, Variant<'_>>> {
    let track_id = ObjectPath::try_from(p.track_id.as_str())
        .map_err(|e| zbus::fdo::Error::Failed(format!("invalid mpris track id: {e}")))?;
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
