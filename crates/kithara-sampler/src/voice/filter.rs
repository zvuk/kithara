use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::filter::{Biquad, Coefficients, Response, StateVariableFilter, SvfDesign, Type};
use num_traits::AsPrimitive;

use crate::{VoiceId, consts};

/// Per-voice filter topology.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum FilterKind {
    /// Disabled filter: signal passes unmodified.
    #[default]
    Bypass,
    /// Second-order trapezoidal state-variable filter (`kithara-dsp::filter::StateVariableFilter`).
    Svf(Response),
    /// Second-order RBJ biquad section (`kithara-dsp::filter::Biquad`).
    Biquad(Type<f64>),
}

/// Per-voice filter settings applied before the amplitude envelope.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct VoiceFilter {
    kind: FilterKind,
    cutoff_hz: f64,
    q: f64,
}

impl Default for VoiceFilter {
    fn default() -> Self {
        Self::bypass()
    }
}

impl VoiceFilter {
    /// Single-section biquad filter with `kind`, `cutoff_hz`, and resonance `q`.
    #[must_use]
    pub const fn biquad(kind: Type<f64>, cutoff_hz: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::Biquad(kind),
            cutoff_hz,
            q,
        }
    }

    /// Disabled filter.
    #[must_use]
    pub const fn bypass() -> Self {
        Self {
            kind: FilterKind::Bypass,
            cutoff_hz: consts::DEFAULT_CUTOFF_HZ,
            q: std::f64::consts::FRAC_1_SQRT_2,
        }
    }

    pub(crate) fn is_valid(&self, rate: Option<NonZeroU32>) -> bool {
        if self.kind == FilterKind::Bypass {
            return true;
        }
        let max_hz = rate.map_or(f64::MAX, SvfDesign::max_cutoff);
        if !(consts::MIN_CUTOFF_HZ..=max_hz).contains(&self.cutoff_hz)
            || !(consts::MIN_Q..=consts::MAX_Q).contains(&self.q)
        {
            return false;
        }
        let FilterKind::Biquad(kind) = self.kind else {
            return true;
        };
        let Some(rate) = rate else {
            return valid_gain(kind);
        };
        let Some(c) = design(kind, rate, self.cutoff_hz, self.q) else {
            return false;
        };
        let [a1, a2, b0, b1, b2]: [f32; 5] = [c.a1, c.a2, c.b0, c.b1, c.b2].map(AsPrimitive::as_);
        a2.abs() < 1.0 && a1.abs() < 1.0 + a2 && [b0, b1, b2].into_iter().all(f32::is_finite)
    }

    /// State-variable filter with `response`, `cutoff_hz`, and resonance `q`.
    #[must_use]
    pub const fn svf(response: Response, cutoff_hz: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::Svf(response),
            cutoff_hz,
            q,
        }
    }
}

fn valid_gain(kind: Type<f64>) -> bool {
    !matches!(kind, Type::LowShelf(db) | Type::HighShelf(db) | Type::PeakingEQ(db) if !db.is_finite())
}

fn design(kind: Type<f64>, rate: NonZeroU32, hz: f64, q: f64) -> Option<Coefficients<f64>> {
    if !valid_gain(kind) {
        return None;
    }
    Coefficients::from_normalized_params(kind, hz / (f64::from(rate.get()) * 0.5), q).ok()
}

pub(crate) struct ChunkMod {
    pub(crate) cutoffs_oct: [f64; consts::VOICE_CHUNK],
    pub(crate) q_offsets: [f64; consts::VOICE_CHUNK],
    pub(crate) len: usize,
}

pub(crate) struct FilterSlot {
    biquad: Biquad,
    cached_biquad: Option<(Type<f64>, f64, f64, NonZeroU32)>,
    owner: Option<VoiceId>,
    svf: Vec<StateVariableFilter<1>>,
}

impl FilterSlot {
    pub(crate) fn new(channels: NonZeroUsize) -> Self {
        Self {
            biquad: Biquad::new(channels, consts::BIQUAD_SECTIONS)
                .expect("invariant: validated single-section biquad shape is valid"),
            cached_biquad: None,
            owner: None,
            svf: (0..channels.get())
                .map(|_| StateVariableFilter::new())
                .collect(),
        }
    }

    pub(crate) fn bind_voice(&mut self, id: VoiceId) {
        if self.owner != Some(id) {
            for channel in &mut self.svf {
                channel.reset();
            }
            self.biquad.reset();
            self.cached_biquad = None;
            self.owner = Some(id);
        }
    }

    pub(crate) fn process_chunk(
        &mut self,
        filter: VoiceFilter,
        planes: &mut [[f32; consts::VOICE_CHUNK]; consts::MAX_CHANNELS],
        mods: &ChunkMod,
        rate: NonZeroU32,
    ) {
        if filter.kind == FilterKind::Bypass {
            return;
        }
        let max_hz = SvfDesign::max_cutoff(rate).max(consts::MIN_CUTOFF_HZ);
        let mut cutoffs = [filter.cutoff_hz; consts::VOICE_CHUNK];
        for (hz, &oct) in cutoffs[..mods.len].iter_mut().zip(&mods.cutoffs_oct) {
            if oct != 0.0 {
                *hz *= oct.exp2();
            }
            *hz = (*hz).clamp(consts::MIN_CUTOFF_HZ, max_hz);
        }
        let mut refs = planes.each_mut().map(|p| &mut p[..]);
        let refs = &mut refs[..self.svf.len()];
        let mut start = 0;
        while start < mods.len {
            let hz = cutoffs[start];
            let dq = mods.q_offsets[start];
            let q = (filter.q + dq).clamp(consts::MIN_Q, consts::MAX_Q);
            let mut end = start + 1;
            while end < mods.len
                && mods.q_offsets[end] == dq
                && (matches!(filter.kind, FilterKind::Svf(_)) || cutoffs[end] == hz)
            {
                end += 1;
            }
            let run = start..end;
            let hz_run = &cutoffs[run.clone()];
            let ok = match filter.kind {
                FilterKind::Bypass => return,
                FilterKind::Svf(response) => {
                    self.svf
                        .iter_mut()
                        .zip(refs.iter_mut())
                        .all(|(filter, plane)| {
                            filter
                                .process(
                                    std::slice::from_mut(plane),
                                    run.clone(),
                                    hz_run,
                                    rate,
                                    q,
                                    response,
                                )
                                .is_ok()
                        })
                }
                FilterKind::Biquad(kind) => {
                    self.retune(kind, rate, hz, q) && self.biquad.process(refs, run.clone()).is_ok()
                }
            };
            if !ok {
                for plane in &mut *refs {
                    plane[run.clone()].fill(0.0);
                }
            }
            start = end;
        }
    }

    fn retune(&mut self, kind: Type<f64>, rate: NonZeroU32, hz: f64, q: f64) -> bool {
        let key = (kind, hz, q, rate);
        if self.cached_biquad == Some(key) {
            return true;
        }
        if !design(kind, rate, hz, q).is_some_and(|c| self.biquad.retune(0, c).is_ok()) {
            return false;
        }
        self.cached_biquad = Some(key);
        true
    }
}
