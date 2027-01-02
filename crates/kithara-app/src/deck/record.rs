use std::array;

use kithara::{
    abr::{AbrHandle, AbrMode},
    effects::{GainDb, eq::EqBandConfig},
    events::TrackId,
    host::{DeckId, HostOwned},
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, Instant},
    },
    play::{
        DeckFxChange, Pitch, PitchStep, PlayError, Position, ResourcePrep, RouteKnob, SyncStatus,
        TrackSettings, TrackSettingsChange, WarpControls,
    },
    queue::{QueueCommand, QueueConfig, QueueConfigPatch, QueueError, Transition},
    signal::SegmentId,
};
use kithara_app_library::{Playable, ResolvedStream};
use kithara_command::{Refused, Seq, When};
use kithara_config::Configure;
use media_seq::MediaSeq;
use num_traits::ToPrimitive;
use tracing::{debug, error};

use super::{EqMode, TempoPercent};
use crate::{
    catalog::{Catalog, CatalogError},
    config::AppConfig,
    engine::DeckSnapshot,
    mix::MixStrip,
    pools::{self, AppHost, AppPools, AppQueue, AppQueueControl, AppQueueSnapshot},
    signal::{SignalOutputContext, applied_eq_active, loaded_signal_origin},
    state::{GridPost, StateController},
};

/// One deck on the engine thread. Dropping it cancels the deck's tasks.
pub struct DeckRecord {
    pub(super) letter: &'static str,
    pub(super) catalogue: Catalog,
    pub(super) queue: HostOwned<AppQueue>,
    pub(super) strip: MixStrip,
    pub(super) eq_bands: Vec<GainDb>,
    cancel: CancelToken,
    media_seq: MediaSeq,
    zero_positions: [ZeroPosition; 4],
    controller: StateController,
    tempo: Option<TempoPercent>,
}

#[derive(Default)]
struct ZeroPosition {
    confirmed: Option<(Seq, f32)>,
    admitted: Vec<(Seq, f32)>,
}

impl ZeroPosition {
    fn admit(&mut self, value: RouteKnob, admitted: Option<Seq>, zero_position: f32) {
        match (f32::from(value) == 0.0, admitted) {
            (true, Some(seq)) => self.admitted.push((seq, zero_position)),
            (_, None) => {
                self.confirmed = None;
                self.admitted.clear();
            }
            (false, Some(_)) => {}
        }
    }

    fn resolve<P>(&mut self, authority: Option<Seq>, amount: RouteKnob, pending: P) -> f32
    where
        P: Fn(Seq) -> bool,
    {
        if let Some(seq) = authority
            && let Some(&(_, position)) = self.admitted.iter().rev().find(|(edit, _)| *edit == seq)
        {
            self.confirmed = Some((seq, position));
        } else if self
            .confirmed
            .is_some_and(|(seq, _)| Some(seq) != authority)
        {
            self.confirmed = None;
        }
        self.admitted.retain(|(seq, _)| pending(*seq));
        self.confirmed
            .filter(|&(seq, _)| f32::from(amount) == 0.0 && authority == Some(seq))
            .map_or(0.0, |(_, position)| position)
    }
}

impl DeckRecord {
    pub(super) fn advance(&self) {
        if let Err(error) = self.queue().next(Transition::Crossfade) {
            error!(%error, "advance to next track failed");
        } else {
            self.refresh();
        }
    }

    pub(crate) fn bump_queue_rev(&mut self) {
        media_seq::bump_queue_rev(&mut self.media_seq);
    }

    pub(super) fn eq_mode_change(&self, current: EqMode, next: EqMode) -> Option<EqModeChange> {
        let Some(gains) = current.remap(next, &self.eq_bands) else {
            error!(
                deck = %self.id(),
                ?current,
                requested = ?next,
                bands = self.eq_bands.len(),
                "EQ mode state does not match its band layout"
            );
            return None;
        };

        Some(EqModeChange {
            previous: current.layout(&self.eq_bands),
            next: next.layout(&gains),
            gains,
        })
    }

    pub(super) fn is_playing(&self) -> bool {
        self.queue().is_playing()
            && !media_seq::is_stopped(
                &self.media_seq,
                self.queue().current().map(|track| track.id),
            )
    }

    pub(crate) fn load(
        &mut self,
        track: &Playable,
        resolved: Option<ResolvedStream>,
        config: &AppConfig,
    ) -> Result<(), CatalogError> {
        let queue = self.queue.control().clone();
        self.catalogue
            .load_onto_resolved(&queue, track, resolved, config)?;
        self.bump_queue_rev();
        Ok(())
    }

    pub(super) fn open(
        letter: &'static str,
        strip: MixStrip,
        config: &AppConfig,
        host: &mut AppHost,
        controller: impl FnOnce(&HostOwned<AppQueue>, &CancelToken, GridPost) -> StateController,
    ) -> Result<Self, PlayError> {
        let cancel = config.shutdown.child();

        let prep = ResourcePrep::builder()
            .worker(config.worker.clone())
            .warp(config.warp.clone())
            .block_on_underrun(host.is_offline())
            .cancel(cancel.child())
            .build();

        let mut queue_config = QueueConfig::with_factory(pools::factory(host.settings()))
            .prep(prep)
            .store(config.store.clone())
            .cancel(cancel.clone())
            .track(
                TrackSettings::builder()
                    .controls(
                        config
                            .warp
                            .available_controls(WarpControls::builder().pitch(Pitch::HELD).build())
                            .unwrap_or_default(),
                    )
                    .build(),
            )
            .build();

        let mut layout = QueueConfigPatch::default();
        layout.mixer.eq_bands = Some(if config.eq_bands == EqMode::ThreeBand.bands().len() {
            EqMode::FourBand.bands().len()
        } else {
            config.eq_bands
        });
        for patch in [config.queue.clone(), layout] {
            queue_config
                .apply(patch)
                .map_err(|error| PlayError::InvalidConfiguration {
                    reason: error.to_string(),
                })?;
        }

        let queue = host.insert(AppQueue::new(queue_config))?;
        let grids = GridPost::new(queue.id(), host.poster());
        let controller = controller(&queue, &cancel, grids);
        let eq_bands = vec![GainDb::default(); config.eq_bands];

        Ok(Self {
            letter,
            queue,
            strip,
            eq_bands,
            cancel,
            controller,
            catalogue: Catalog::default(),
            media_seq: MediaSeq::default(),
            zero_positions: Default::default(),
            tempo: None,
        })
    }

    pub(super) fn pause(&mut self) {
        self.queue().pause();
        self.refresh();
    }

    pub(super) fn play(&mut self) {
        media_seq::clear_stop(&mut self.media_seq);
        self.queue().play();
        self.refresh();
    }

    pub(crate) fn refresh(&self) {
        self.controller.refresh_continuous();
    }

    pub(crate) fn route(
        &mut self,
        unit: usize,
        value: RouteKnob,
        zero_position: f32,
    ) -> Result<Option<Seq>, QueueError> {
        let admitted = self
            .queue()
            .fx(When::Next, vec![DeckFxChange::Route { unit, value }])?;
        if let Some(position) = self.zero_positions.get_mut(unit) {
            position.admit(value, admitted, zero_position);
        }
        Ok(admitted)
    }

    fn seek_bound(&mut self, command: QueueCommand<AppPools>) {
        let mut ticket = match self.queue().post(command) {
            Ok(ticket) => ticket,
            Err(error) => {
                error!(%error, "bound seek failed");
                return;
            }
        };
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match ticket.wait_until(deadline) {
                Ok(Ok(_)) => {
                    self.refresh();
                    media_seq::bump_seek_seq(&mut self.media_seq);
                    return;
                }
                Ok(Err(Refused::Owner(error))) => {
                    debug!(%error, "stale or refused bound seek");
                    return;
                }
                Ok(Err(Refused::Unanswered)) => {
                    error!("bound seek unanswered");
                    return;
                }
                Err(pending) if Instant::now() >= deadline => {
                    drop(pending);
                    error!("bound seek timed out");
                    return;
                }
                Err(pending) => ticket = pending,
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn seek_to(&mut self, target: f64) -> bool {
        if let Err(error) = self.queue().seek(target) {
            error!(%error, "seek failed");
            return false;
        }
        self.refresh();
        media_seq::bump_seek_seq(&mut self.media_seq);
        true
    }

    pub(super) fn seek_track(
        &mut self,
        item: TrackId,
        signal_origin: u64,
        segment: SegmentId,
        to: Position,
    ) {
        self.seek_bound(QueueCommand::SeekTrack {
            item,
            signal_origin,
            segment,
            to,
        });
    }

    pub(super) fn set_eq_gain(&mut self, band: usize, gain: GainDb) {
        let Some(slot) = self.eq_bands.get_mut(band) else {
            return;
        };
        *slot = gain;

        if let Err(e) = self.queue().set_eq_gain(band, f32::from(gain)) {
            debug!(band, db = f32::from(gain), error = ?e, "set EQ gain deferred");
        }
    }

    pub(super) fn set_eq_layout(&self, layout: &[EqBandConfig]) -> bool {
        self.queue()
            .set_eq_layout(layout.to_vec())
            .inspect_err(|error| error!(deck = %self.id(), ?error, "EQ layout refused"))
            .is_ok()
    }

    pub(super) fn set_quality(
        &mut self,
        track: TrackId,
        variant: Option<usize>,
        resolved: Option<ResolvedStream>,
        config: &AppConfig,
    ) {
        let queue = self.queue.control().clone();
        if queue.current().is_none_or(|current| current.id != track) {
            return;
        }
        if self.catalogue.get(track).is_some() {
            if let Err(error) = self
                .catalogue
                .select_quality_resolved(&queue, track, variant, resolved, config)
            {
                error!(%error, "source quality change refused");
            }
            return;
        }
        let handle = queue.current_abr_handle();
        let requested = variant.map_or(AbrMode::Auto(None), AbrMode::manual);

        if let Some(handle) = &handle
            && let Err(error) = handle.set_mode(requested)
        {
            error!("abr mode failed: {error:?}");
        }

        let mode = handle.as_ref().and_then(AbrHandle::mode);
        self.controller.mutate(|state| state.abr_mode = mode);
    }

    pub(super) fn set_tempo(&mut self, tempo: TempoPercent) {
        match self
            .queue()
            .configure_track(TrackSettingsChange::Speed(tempo.speed()))
        {
            Ok(()) => self.tempo = Some(tempo),
            Err(e) => error!(speed = tempo.speed(), error = %e, "tempo refused"),
        }
    }

    pub(crate) fn snapshot(
        &mut self,
        published: &Arc<AppQueueSnapshot>,
        mut signal_output: SignalOutputContext,
    ) -> DeckSnapshot {
        let mut zero_positions = [0.0; 4];
        let routes = array::from_fn(|unit| {
            let route = published.fx_route(unit)?;
            let amount = RouteKnob::checked(route.value()?.to_f32()?)?;
            zero_positions[unit] =
                self.zero_positions[unit]
                    .resolve(route.authority(), amount, |seq| published.edit_pending(seq));
            Some(amount)
        });
        let filter = published.mix_settings().filter();
        let sync_default = matches!(published.sync_default, Some(true));
        let sync_owns_tempo = published
            .track
            .as_ref()
            .and_then(|track| track.sync)
            .map_or(sync_default, |sync| {
                matches!(
                    sync.status,
                    SyncStatus::WaitingForGrid { .. }
                        | SyncStatus::Preparing
                        | SyncStatus::Scheduled { .. }
                        | SyncStatus::Correcting { .. }
                        | SyncStatus::On
                )
            });
        if sync_owns_tempo {
            self.tempo = None;
        }
        let actual_speed = published
            .track
            .as_ref()
            .filter(|track| {
                track.consumed_epoch.is_some()
                    && track
                        .mark
                        .is_some_and(|mark| mark.lane.segment == track.segment)
            })
            .map(|track| track.speed);
        let tempo = self
            .tempo
            .or_else(|| actual_speed.map(TempoPercent::at_speed))
            .unwrap_or(TempoPercent::DEFAULT);
        let queue = self.queue();
        signal_output.active_source = loaded_signal_origin(queue);
        signal_output.crossfade_active = queue.is_crossfading();
        signal_output.eq_active = applied_eq_active(queue);
        signal_output.pitch = queue.applied_controls().as_ref().map(WarpControls::pitch);
        self.controller.read(|state| {
            let mut snap = DeckSnapshot::builder()
                .id(self.id())
                .letter(self.letter)
                .strip(self.strip)
                .eq_bands(self.eq_bands.clone())
                .tempo(tempo)
                .published(Arc::clone(published))
                .settings(queue.track_settings())
                .warp_controls_available(queue.warp_controls().is_some())
                .signal_output(&signal_output)
                .state(state)
                .maybe_catalogue(
                    state
                        .current_track_index
                        .and_then(|index| state.tracks.get(index))
                        .and_then(|track| self.catalogue.get(track.id)),
                )
                .build();
            snap.routes = routes;
            snap.zero_positions = zero_positions;
            snap.filter = filter;
            media_seq::attach(&self.media_seq, &mut snap);
            snap
        })
    }

    pub(super) fn step_pitch(&self, step: PitchStep) {
        if let Err(error) = self.queue().step_pitch(step) {
            error!(deck = %self.id(), ?step, %error, "pitch step refused");
        }
    }

    delegate::delegate! {
        to self.queue {
            #[must_use]
            pub fn id(&self) -> DeckId;
            #[call(control)]
            pub(crate) fn queue(&self) -> &AppQueueControl;
        }
    }
}

impl Drop for DeckRecord {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DeckRecord {
    pub(super) fn seek_by(&mut self, delta: f64) {
        if !delta.is_finite() {
            return;
        }
        if let Some(position) = self.queue().position_seconds() {
            let target = (position + delta).max(0.0);
            if self
                .queue()
                .duration_seconds()
                .is_some_and(|duration| target > duration)
            {
                self.advance();
            } else {
                self.seek_to(target);
            }
        }
    }

    pub(super) fn seek_position(&mut self, queue_rev: u64, track_index: usize, seconds: f64) {
        if self.media_seq.queue_rev == queue_rev
            && self.queue().current_index() == Some(track_index)
            && seconds.is_finite()
            && seconds >= 0.0
            && self
                .queue()
                .duration_seconds()
                .is_none_or(|duration| seconds <= duration)
        {
            self.seek_to(seconds);
        }
    }

    pub(super) fn stop(&mut self) {
        if self.seek_to(0.0) {
            self.queue().pause();
            self.refresh();
            self.media_seq.stopped_track = self.queue().current().map(|track| track.id);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "media.rs"]
mod media_seq;
#[cfg(target_arch = "wasm32")]
#[path = "web.rs"]
mod media_seq;

pub(super) struct EqModeChange {
    pub(super) gains: Vec<GainDb>,
    pub(super) next: Vec<EqBandConfig>,
    pub(super) previous: Vec<EqBandConfig>,
}

#[cfg(test)]
mod tests {
    use kithara_command::mailbox;
    use kithara_test_utils::kithara;

    use super::{RouteKnob, ZeroPosition};

    #[kithara::test]
    fn confirmed_side_zero_survives_refused_opposite_zero_and_refused_reset() {
        let (postbox, _mailbox) = mailbox::<(), ()>();
        let next_seq = || postbox.post(()).expect("open").seq();
        let zero = RouteKnob::default();
        let nonzero = RouteKnob::checked(0.5).expect("route");

        let mut slot = ZeroPosition::default();
        let send_zero = next_seq();
        slot.admit(zero, Some(send_zero), -0.07);
        assert_eq!(slot.resolve(None, zero, |seq| seq == send_zero), 0.0);
        assert_eq!(slot.resolve(Some(send_zero), zero, |_| false), -0.07);

        let opposite_zero = next_seq();
        slot.admit(zero, Some(opposite_zero), 0.07);
        assert_eq!(
            slot.resolve(Some(send_zero), zero, |seq| seq == opposite_zero),
            -0.07
        );
        assert_eq!(slot.resolve(Some(send_zero), zero, |_| false), -0.07);

        let refused_reset = next_seq();
        slot.admit(zero, Some(refused_reset), 0.0);
        assert_eq!(
            slot.resolve(Some(send_zero), zero, |seq| seq == refused_reset),
            -0.07
        );
        assert_eq!(slot.resolve(Some(send_zero), zero, |_| false), -0.07);

        let refused_nonzero = next_seq();
        slot.admit(nonzero, Some(refused_nonzero), 0.5);
        assert_eq!(slot.resolve(Some(send_zero), zero, |_| false), -0.07);

        let confirmed_reset = next_seq();
        slot.admit(zero, Some(confirmed_reset), 0.0);
        assert_eq!(slot.resolve(Some(confirmed_reset), zero, |_| false), 0.0);

        let insert_zero = next_seq();
        slot.admit(zero, Some(insert_zero), 0.07);
        assert_eq!(slot.resolve(Some(insert_zero), zero, |_| false), 0.07);
        let confirmed_nonzero = next_seq();
        slot.admit(nonzero, Some(confirmed_nonzero), 0.5);
        assert_eq!(
            slot.resolve(Some(confirmed_nonzero), nonzero, |_| false),
            0.0
        );
    }
}
