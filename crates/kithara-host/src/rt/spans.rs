use std::{iter, ops::Range};

use firewheel::node::ProcStore;
use kithara_sync::SessionAnchor;

use crate::settings::HostSettings;

/// The settings and the beat anchor the render graph applies from one frame
/// of a block on.
#[derive(Clone, Copy, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, vis = "pub(crate)")]
pub(crate) struct Span {
    /// Frames from the block start to the span's first frame.
    pub(crate) offset: usize,
    #[field(get(copy))]
    pub(crate) settings: HostSettings,
    /// None until the transport anchors the beats on a stream.
    #[field(get(copy))]
    pub(crate) anchor: Option<SessionAnchor>,
}

impl Span {
    pub(crate) const fn new(
        offset: usize,
        settings: HostSettings,
        anchor: Option<SessionAnchor>,
    ) -> Self {
        Self {
            offset,
            settings,
            anchor,
        }
    }
}

/// The block's applied settings/anchor spans, published by the session
/// transport and read by RT DSP nodes from [`ProcStore`].
pub(crate) struct AppliedSpans {
    /// The spans of the block rendering now that end where a later one
    /// starts, in frame order. Storage holds one per batch the inbox can have
    /// in flight, so the audio thread never grows it.
    pub(crate) closed: Vec<Span>,
    /// The span the block rendering now ends in; the next block starts in it.
    pub(crate) current: Span,
}

impl AppliedSpans {
    pub(crate) fn new(settings: HostSettings, capacity: usize) -> Self {
        Self {
            closed: Vec::with_capacity(capacity),
            current: Span::new(0, settings, None),
        }
    }

    pub(crate) fn begin_block(&mut self) {
        self.closed.clear();
        self.current.offset = 0;
    }
}

struct AppliedSpansSlot(Option<AppliedSpans>);

pub(crate) fn install_applied_spans(
    store: &mut ProcStore,
    settings: HostSettings,
    capacity: usize,
) -> Result<(), &'static str> {
    store
        .insert(AppliedSpansSlot(Some(AppliedSpans::new(
            settings, capacity,
        ))))
        .map_err(|_| "session applied spans store slot already exists")
}

pub(crate) fn take_applied_spans(store: &mut ProcStore) -> Option<AppliedSpans> {
    store
        .try_get_mut::<AppliedSpansSlot>()
        .and_then(|slot| slot.0.take())
}

pub(crate) fn put_applied_spans(store: &mut ProcStore, spans: Option<AppliedSpans>) {
    if let Some(slot) = store.try_get_mut::<AppliedSpansSlot>() {
        slot.0 = spans;
    }
}

/// Every span of the block of `frames` frames rendering now, in frame order,
/// with the block frames it covers; none until the transport is installed.
pub(crate) fn applied_spans(
    store: &ProcStore,
    frames: usize,
) -> Option<impl Iterator<Item = (Range<usize>, Span)> + Clone + '_> {
    store
        .try_get::<AppliedSpansSlot>()
        .and_then(|slot| slot.0.as_ref())
        .map(move |state| {
            let spans = state
                .closed
                .iter()
                .copied()
                .chain(iter::once(state.current));
            let ends = spans
                .clone()
                .skip(1)
                .map(|span| span.offset)
                .chain(iter::once(frames));
            spans.zip(ends).map(|(span, end)| (span.offset..end, span))
        })
}

/// Visit the applied target tempo as a half-beat duration for each master range.
pub(crate) fn master_timing(
    store: &ProcStore,
    frames: usize,
    visit: &mut dyn FnMut(Range<usize>, f64),
) {
    if let Some(spans) = applied_spans(store, frames) {
        for (range, span) in spans {
            let bpm = span.settings().tempo().beats_per_minute();
            visit(range, 30.0 / bpm);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use std::num::NonZeroU32;

    use firewheel::{
        clock::InstantSamples,
        dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
        log::{RealtimeLoggerConfig, realtime_logger},
        mask::{ConnectedMask, ConstantMask, SilenceMask},
        node::{NUM_SCRATCH_BUFFERS, ProcExtra, ProcInfo, ProcStore, StreamStatus},
    };
    use kithara_config::LiveConfig;
    use kithara_platform::time::Duration;

    use super::{AppliedSpans, AppliedSpansSlot, Span};
    use crate::{
        consts,
        settings::{HostSettings, HostSettingsChange},
    };

    pub(crate) fn proc_info_at(clock_samples: i64) -> ProcInfo {
        let rate = NonZeroU32::new(consts::TRANSPORT_SAMPLE_RATE)
            .expect("invariant: static test sample rate is non-zero");
        ProcInfo {
            sample_rate: rate,
            frames: consts::TRANSPORT_BLOCK_FRAMES,
            in_silence_mask: SilenceMask::default(),
            out_silence_mask: SilenceMask::default(),
            in_constant_mask: ConstantMask::default(),
            out_constant_mask: ConstantMask::default(),
            in_connected_mask: ConnectedMask::default(),
            out_connected_mask: ConnectedMask::default(),
            total_cpu_seconds_recip: 1.0,
            process_to_playback_delay: None,
            did_just_unbypass: false,
            last_marker_instant: InstantSamples(0),
            sample_rate_recip: f64::from(consts::TRANSPORT_SAMPLE_RATE).recip(),
            clock_samples: InstantSamples(clock_samples),
            duration_since_stream_start: Duration::ZERO,
            stream_status: StreamStatus::empty(),
            dropped_frames: 0,
        }
    }

    pub(crate) fn empty_proc_extra(store: ProcStore) -> ProcExtra {
        let (logger, _logger_rx) = realtime_logger(RealtimeLoggerConfig::default());
        ProcExtra {
            logger,
            store,
            scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(
                consts::TRANSPORT_BLOCK_FRAMES,
            ),
            declick_values: DeclickValues::new(
                NonZeroU32::new(16).expect("invariant: static fade is non-zero"),
            ),
        }
    }

    /// A store whose spans applied each of `changes` at its frame offset.
    pub(crate) fn settings_store(changes: &[(usize, HostSettingsChange)]) -> ProcStore {
        let mut settings = HostSettings::default();
        let mut spans = AppliedSpans::new(settings, changes.len().max(1));
        for &(offset, change) in changes {
            settings.apply_change(change);
            if offset > spans.current.offset {
                spans.closed.push(spans.current);
            }
            spans.current = Span::new(offset, settings, None);
        }
        let mut store = ProcStore::with_capacity(1);
        assert!(store.insert(AppliedSpansSlot(Some(spans))).is_ok());
        store
    }
}
