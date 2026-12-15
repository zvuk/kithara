use std::num::NonZeroU32;

const MAX_REDUCTION_DB: f64 = 6.0;
const ATTACK_SECONDS: f64 = 0.030;
const ATTACK_POLE_FACTOR: f64 = 2.146_193_220_620_583;
const POWER_SECONDS: f64 = 0.040;
/// Learned loudness compensation changes slowly on active audio and is retained
/// across silent gaps. The current power ratio bounds what may actually apply.
const MAKEUP_SECONDS: f64 = 0.300;
const KNEE_DB: f64 = 6.0;
const SILENT_POWER: f64 = 1e-24;
const SETTLED_DB: f64 = 1e-9;

/// Two attack poles reach 63.2 percent of a step in 30 ms, preserving the first
/// 10 ms within 1 dB even for a 6 dB step. Release poles settle a 6 dB reduction
/// below 1 dB within an eighth note. Power matching measures before make-up.
#[derive(Debug)]
pub(super) struct Dynamics {
    reduction: [f64; 2],
    learned_makeup_db: f64,
    input_power: f64,
    compressed_power: f64,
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
            learned_makeup_db: 0.0,
            input_power: 0.0,
            compressed_power: 0.0,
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
        self.attack_step = -(-ATTACK_POLE_FACTOR * seconds_per_frame / ATTACK_SECONDS).exp_m1();
        self.release_step = -(-100.0_f64.ln() * seconds_per_frame / eighth_seconds).exp_m1();
        self.power_step = -(-seconds_per_frame / POWER_SECONDS).exp_m1();
        self.makeup_step = -(-seconds_per_frame / MAKEUP_SECONDS).exp_m1();
    }

    /// Discards processing history at exact bypass, preserving the unconsumed meter.
    pub(super) fn bypass(&mut self) {
        self.reduction = [0.0; 2];
        self.learned_makeup_db = 0.0;
        self.input_power = 0.0;
        self.compressed_power = 0.0;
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
            if *stage < SETTLED_DB {
                *stage = 0.0;
            }
            target = *stage;
        }
        self.peak_reduction_db = self.peak_reduction_db.max(target * amount);
        let compression_gain = db_gain(-target);
        self.input_power += self.power_step * (power - self.input_power);
        self.compressed_power +=
            self.power_step * (power * compression_gain * compression_gain - self.compressed_power);
        if power <= SILENT_POWER {
            self.compressed_power += self.release_step * (self.input_power - self.compressed_power);
        }
        let matched = if self.compressed_power > SILENT_POWER {
            (10.0 * (self.input_power / self.compressed_power).log10()).clamp(0.0, MAX_REDUCTION_DB)
        } else {
            0.0
        };
        if power > SILENT_POWER {
            self.learned_makeup_db += self.makeup_step * (matched - self.learned_makeup_db);
            if self.learned_makeup_db < SETTLED_DB {
                self.learned_makeup_db = 0.0;
            }
        }
        let verified = if requested == 0.0 {
            matched.min(self.reduction[0])
        } else {
            matched
        };
        let applied_makeup = self.learned_makeup_db.min(verified);
        if self.input_power < SILENT_POWER {
            self.input_power = 0.0;
            self.compressed_power = 0.0;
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
    let knee = if over <= -KNEE_DB * 0.5 {
        0.0
    } else if over < KNEE_DB * 0.5 {
        (over + KNEE_DB * 0.5).powi(2) / (2.0 * KNEE_DB)
    } else {
        over
    };
    (slope * knee).clamp(0.0, MAX_REDUCTION_DB)
}

fn db_gain(db: f64) -> f64 {
    (db * std::f64::consts::LN_10 / 20.0).exp()
}
