//! Output meter readers. The queue owner counts them and keeps one render
//! activation while any reader is open.

use kithara_bufpool::HasPool;
use kithara_command::Seq;
use kithara_play::{Outbox, OutputMeterReport, TrackFactory};

use super::{Queue, QueueCommand, QueueControl};
use crate::QueueError;

/// One reader of the peaks at the deck's measurement point.
///
/// The first open reader starts a fresh measurement and closing the last one
/// stops it. Readers share the measurement but keep their own poll cursor.
/// Closing or dropping the reader retires it without waiting for the owner.
pub struct OutputMeter<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    control: Option<QueueControl<S>>,
    polled: Option<(Seq, u64)>,
}

impl<S> OutputMeter<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Retires this reader; later reads return `None`.
    pub fn close(&mut self) {
        let Some(control) = self.control.take() else {
            return;
        };
        if control
            .post(QueueCommand::OutputMeter(Registration { opens: false }))
            .is_err()
        {
            tracing::debug!("output meter reader outlived its queue owner");
        }
    }

    fn current(&self) -> Option<OutputMeterReport> {
        let control = self.control.as_ref()?;
        if control.is_closed() {
            return None;
        }
        control.output_window()
    }

    /// Linear absolute peaks, left then right, of the latest complete window.
    #[must_use]
    pub fn latest(&self) -> Option<[f32; 2]> {
        self.current().map(|report| report.peaks)
    }

    /// Linear absolute peaks, left then right, of the latest complete window
    /// this reader has yet to poll.
    pub fn poll(&mut self) -> Option<[f32; 2]> {
        let report = self.current()?;
        let window = (report.activation, report.sequence);
        if self.polled == Some(window) {
            return None;
        }
        self.polled = Some(window);
        Some(report.peaks)
    }
}

impl<S> Drop for OutputMeter<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.close();
    }
}

/// Opens or retires one output meter reader; only a reader creates it.
#[doc(hidden)]
pub struct Registration {
    opens: bool,
}

/// Open readers and whether the deck still measures for them.
#[derive(Default)]
pub(super) struct MeterReaders {
    open: usize,
    rendering: bool,
}

impl<S> QueueControl<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Opens a reader of this deck's output peaks.
    ///
    /// # Errors
    /// Returns a closed queue.
    pub fn open_output_meter(&self) -> Result<OutputMeter<S>, QueueError> {
        self.call(QueueCommand::OutputMeter(Registration { opens: true }))?;
        Ok(OutputMeter {
            control: Some(self.clone()),
            polled: None,
        })
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    /// Starts a fresh activation for open readers, or stops the deck measuring
    /// once none remain. A full deck inbox leaves the change to a later pass.
    pub(super) fn reconcile_output_meter(&mut self, out: &mut Outbox<'_>) {
        let wanted = self.meters.open > 0 && self.ensure_open().is_ok();
        let enable = wanted && self.deck.meter_activation.is_none();
        if !enable && (wanted || !self.meters.rendering) {
            return;
        }
        match out.set_output_meter_enabled(enable) {
            Ok(seq) => {
                self.meters.rendering = enable;
                self.deck.meter_activation = enable.then_some(seq);
            }
            Err(error) => {
                tracing::debug!(%error, enable, "output meter change waits for a later pass");
            }
        }
    }

    pub(super) fn register_output_meter(
        &mut self,
        registration: &Registration,
        out: &mut Outbox<'_>,
    ) {
        if registration.opens {
            self.meters.open += 1;
        } else {
            self.meters.open = self.meters.open.saturating_sub(1);
            if self.meters.open == 0 {
                self.deck.meter_activation = None;
            }
        }
        self.reconcile_output_meter(out);
    }
}
