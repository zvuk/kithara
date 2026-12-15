use std::num::NonZeroU32;

use kithara_dsp::param::{SmoothedParam64, SmootherConfig};

use crate::consts;

/// Two attack poles reach 63.2 percent of a step in 30 ms, preserving the first
/// 10 ms within 1 dB even for a 6 dB step. Release poles settle a 6 dB reduction
/// below 1 dB within an eighth note. Power matching measures before make-up.
#[derive(Debug)]
pub(super) struct Dynamics {
    reduction: [f64; 2],
    learned_makeup_db: SmoothedParam64,
    input_power: SmoothedParam64,
    compressed_power: SmoothedParam64,
    peak_reduction_db: f64,
    attack_step: f64,
    release_step: f64,
    power_step: f64,
    makeup_step: f64,
}

impl Dynamics {
    pub(super) fn new(rate: NonZeroU32, eighth_seconds: f64) -> Self {
        let mut state = Self {
            reduction: [0.0; 2],
            learned_makeup_db: SmoothedParam64::new(0.0, 0.0, SmootherConfig::default(), rate),
            input_power: SmoothedParam64::new(0.0, 0.0, SmootherConfig::default(), rate),
            compressed_power: SmoothedParam64::new(0.0, 0.0, SmootherConfig::default(), rate),
            peak_reduction_db: 0.0,
            attack_step: 0.0,
            release_step: 0.0,
            power_step: 0.0,
            makeup_step: 0.0,
        };
        state.retune(rate, eighth_seconds);
        state
    }

    pub(super) fn retune(&mut self, rate: NonZeroU32, eighth_seconds: f64) {
        let seconds_per_frame = f64::from(rate.get()).recip();
        self.attack_step = -(-consts::GLUE_ATTACK_POLE_FACTOR * seconds_per_frame
            / consts::GLUE_ATTACK_SECONDS)
            .exp_m1();
        self.release_step = -(-100.0_f64.ln() * seconds_per_frame / eighth_seconds).exp_m1();
        self.power_step = -(-seconds_per_frame / consts::GLUE_POWER_SECONDS).exp_m1();
        self.makeup_step = -(-seconds_per_frame / consts::GLUE_MAKEUP_SECONDS).exp_m1();
    }

    /// Discards processing history at exact bypass, preserving the unconsumed meter.
    pub(super) fn bypass(&mut self) {
        self.reduction = [0.0; 2];
        for smoother in [
            &mut self.learned_makeup_db,
            &mut self.input_power,
            &mut self.compressed_power,
        ] {
            smoother.set_value(0.0);
            smoother.reset_to_target();
        }
    }

    pub(super) fn take_reduction_db(&mut self) -> f64 {
        std::mem::take(&mut self.peak_reduction_db)
    }

    /// Silence relaxes the power ratio while retaining learned compensation.
    /// Active audio updates that compensation slowly; its applied value is
    /// bounded by current power evidence and the releasing inactive detector.
    pub(super) fn gain(&mut self, peak: f64, power: f64, amount: f64) -> f64 {
        let requested = reduction_db(peak, amount);
        let mut target = requested;
        for stage in &mut self.reduction {
            let step = if target > *stage {
                self.attack_step
            } else {
                self.release_step
            };
            *stage += step * (target - *stage);
            if *stage < consts::GLUE_SETTLED_DB {
                *stage = 0.0;
            }
            target = *stage;
        }
        self.peak_reduction_db = self.peak_reduction_db.max(target * amount);
        let compression_gain = db_gain(-target);
        self.input_power.set_value(power);
        let input_power = self.input_power.next_with_step(self.power_step);
        self.compressed_power
            .set_value(power * compression_gain * compression_gain);
        self.compressed_power.next_with_step(self.power_step);
        if power <= consts::GLUE_SILENT_POWER {
            self.compressed_power.set_value(input_power);
            self.compressed_power.next_with_step(self.release_step);
        }
        let compressed_power = self.compressed_power.current_value();
        let matched = if compressed_power > consts::GLUE_SILENT_POWER {
            (10.0 * (input_power / compressed_power).log10())
                .clamp(0.0, consts::GLUE_MAX_REDUCTION_DB)
        } else {
            0.0
        };
        if power > consts::GLUE_SILENT_POWER {
            self.learned_makeup_db.set_value(matched);
            if self.learned_makeup_db.next_with_step(self.makeup_step) < consts::GLUE_SETTLED_DB {
                self.learned_makeup_db.set_value(0.0);
                self.learned_makeup_db.reset_to_target();
            }
        }
        let verified = if requested == 0.0 {
            matched.min(self.reduction[0])
        } else {
            matched
        };
        let applied_makeup = self.learned_makeup_db.current_value().min(verified);
        if input_power < consts::GLUE_SILENT_POWER {
            for smoother in [&mut self.input_power, &mut self.compressed_power] {
                smoother.set_value(0.0);
                smoother.reset_to_target();
            }
        }
        db_gain((applied_makeup - target) * amount)
    }
}

/// Quadratic soft knee joining unity slope to the selected compression ratio.
fn reduction_db(peak: f64, amount: f64) -> f64 {
    if peak == 0.0 || amount == 0.0 {
        return 0.0;
    }
    let threshold = -6.0 - 18.0 * amount;
    let slope = 1.0 - (1.5 + 2.5 * amount).recip();
    let over = 20.0 * peak.log10() - threshold;
    let knee = if over <= -consts::GLUE_KNEE_DB * 0.5 {
        0.0
    } else if over < consts::GLUE_KNEE_DB * 0.5 {
        (over + consts::GLUE_KNEE_DB * 0.5).powi(2) / (2.0 * consts::GLUE_KNEE_DB)
    } else {
        over
    };
    (slope * knee).clamp(0.0, consts::GLUE_MAX_REDUCTION_DB)
}

fn db_gain(db: f64) -> f64 {
    (db * std::f64::consts::LN_10 / 20.0).exp()
}
