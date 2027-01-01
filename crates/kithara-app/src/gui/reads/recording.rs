use kithara::ui::render::{Node, ReadValue, Scope, StereoLevels};
use num_traits::ToPrimitive;

use super::value::Value;
use crate::recording::RecordingPhase;

pub(in crate::gui) struct RecordingGain;

impl RecordingGain {
    const DB_PER_DECADE: f64 = 20.0;
    const DB_LOG_BASE: f64 = 10.0;
    const SPAN_DB: f64 = 24.0;

    pub(in crate::gui) fn amplitude(travel: f64) -> Option<f32> {
        if !(0.0..=1.0).contains(&travel) {
            return None;
        }
        let db = (travel - 0.5) * Self::SPAN_DB;
        Self::DB_LOG_BASE.powf(db / Self::DB_PER_DECADE).to_f32()
    }
}

pub(super) struct RecordingNode<'phase> {
    phase: &'phase RecordingPhase,
    bytes: String,
    gain_caption: String,
    size: String,
    travel: f64,
}

impl<'a> RecordingNode<'a> {
    pub(super) fn new(phase: &'a RecordingPhase) -> Self {
        const BYTES_PER_TENTH_MB: u64 = 100_000;
        let db = RecordingGain::DB_PER_DECADE * f64::from(phase.pre_gain).log10();
        let rounded = db.round();
        let gain_caption = if phase.pre_gain == 0.0 {
            "−∞ dB".to_owned()
        } else if rounded < 0.0 {
            format!("−{:.0} dB", -rounded)
        } else if rounded > 0.0 {
            format!("+{rounded:.0} dB")
        } else {
            "0 dB".to_owned()
        };
        let size = if phase.is_recording {
            let tenths = phase.bytes_written / BYTES_PER_TENTH_MB;
            format!("{}.{} MB", tenths / 10, tenths % 10)
        } else {
            "— MB".to_owned()
        };
        Self {
            phase,
            bytes: phase.bytes_written.to_string(),
            gain_caption,
            size,
            travel: (0.5 + db / RecordingGain::SPAN_DB).clamp(0.0, 1.0),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a RecordingNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let active = self.phase.is_recording;
        let value = match segment {
            "active" => ReadValue::Bool(active),
            "idle" => ReadValue::Bool(!active),
            "elapsed" => ReadValue::Text(&self.phase.elapsed),
            "bar_timer" => ReadValue::Text(if active { &self.phase.elapsed } else { "" }),
            "timer" => ReadValue::Text(if active { &self.phase.elapsed } else { "—" }),
            "action" => ReadValue::Text(if active { &self.phase.elapsed } else { "REC" }),
            "title" => ReadValue::Text(if active {
                "Recording · click to stop"
            } else {
                "Record the master"
            }),
            "bytes" => ReadValue::Text(&self.bytes),
            "size" => ReadValue::Text(&self.size),
            "clipped" => ReadValue::Bool(self.phase.clipped),
            "gain" => ReadValue::Scalar(f64::from(self.phase.pre_gain)),
            "gain_travel" => ReadValue::Scalar(self.travel),
            "gain_caption" => ReadValue::Text(&self.gain_caption),
            "levels" => {
                let [l, r] = if active {
                    self.phase.peaks
                } else {
                    Default::default()
                };
                ReadValue::Stereo(StereoLevels { l, r, volume: 1.0 })
            }
            "last_error" => ReadValue::Text(self.phase.last_error.as_deref().unwrap_or("")),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
