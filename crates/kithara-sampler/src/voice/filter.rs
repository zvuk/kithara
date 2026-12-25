use std::num::NonZeroU32;

use kithara_dsp::filter::{
    Biquad, Coefficients, Hertz, Response, StateVariableFilter, SvfDesign, Type,
};

use crate::{VoiceId, consts};

/// Per-voice filter topology.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum FilterKind {
    /// Disabled filter: signal passes unmodified.
    #[default]
    Bypass,
    /// Second-order trapezoidal state-variable filter (`kithara-dsp::filter::StateVariableFilter`).
    Svf(Response),
    /// Second-order RBJ biquad section (`kithara-dsp::filter::Biquad`).
    Biquad(Type),
}

/// Per-voice filter settings applied before the amplitude envelope.
#[derive(Clone, Copy, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct VoiceFilter {
    #[field(copy)]
    kind: FilterKind,
    #[field(copy)]
    cutoff_hz: f64,
    #[field(copy)]
    q: f64,
}

impl Default for VoiceFilter {
    fn default() -> Self {
        Self::bypass()
    }
}

impl VoiceFilter {
    /// Disabled filter.
    #[must_use]
    pub const fn bypass() -> Self {
        Self {
            kind: FilterKind::Bypass,
            cutoff_hz: consts::DEFAULT_CUTOFF_HZ,
            q: std::f64::consts::FRAC_1_SQRT_2,
        }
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

    /// Single-section biquad filter with `kind`, `cutoff_hz`, and resonance `q`.
    #[must_use]
    pub const fn biquad(kind: Type, cutoff_hz: f64, q: f64) -> Self {
        Self {
            kind: FilterKind::Biquad(kind),
            cutoff_hz,
            q,
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        match self.kind {
            FilterKind::Bypass => true,
            FilterKind::Svf(_) | FilterKind::Biquad(_) => {
                self.cutoff_hz.is_finite()
                    && self.cutoff_hz >= consts::MIN_CUTOFF_HZ
                    && self.q.is_finite()
                    && (consts::MIN_Q..=consts::MAX_Q).contains(&self.q)
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct ChunkMod {
    pub(crate) cutoffs_oct: [f64; consts::VOICE_CHUNK],
    pub(crate) q_offsets: [f64; consts::VOICE_CHUNK],
    pub(crate) len: usize,
}

pub(crate) struct FilterSlot {
    owner: Option<VoiceId>,
    svf: StateVariableFilter<{ consts::MAX_CHANNELS }>,
    biquad: Biquad,
    cached_biquad: Option<(Type, u64, u64, u32)>,
}

impl Default for FilterSlot {
    fn default() -> Self {
        Self {
            owner: None,
            svf: StateVariableFilter::new(),
            biquad: Biquad::new(consts::FILTER_CHANNELS, consts::BIQUAD_SECTIONS)
                .expect("invariant: 8-channel 1-section biquad shape is valid"),
            cached_biquad: None,
        }
    }
}

impl FilterSlot {
    pub(crate) fn bind_voice(&mut self, id: VoiceId) {
        if self.owner != Some(id) {
            self.svf.reset();
            self.biquad.reset();
            self.cached_biquad = None;
            self.owner = Some(id);
        }
    }

    pub(crate) fn clear_owner(&mut self) {
        self.owner = None;
    }

    pub(crate) fn process_chunk(
        &mut self,
        filter: VoiceFilter,
        planes: &mut [[f32; consts::VOICE_CHUNK]; consts::MAX_CHANNELS],
        mods: &ChunkMod,
        rate: NonZeroU32,
    ) {
        if mods.len == 0 {
            return;
        }
        match filter.kind {
            FilterKind::Bypass => {}
            FilterKind::Svf(response) => self.run_svf(filter, response, planes, (mods, rate)),
            FilterKind::Biquad(kind) => self.run_biquad(filter, kind, planes, (mods, rate)),
        }
    }

    fn run_svf(
        &mut self,
        filter: VoiceFilter,
        response: Response,
        planes: &mut [[f32; consts::VOICE_CHUNK]; consts::MAX_CHANNELS],
        (mods, rate): (&ChunkMod, NonZeroU32),
    ) {
        let (len, max_hz) = (mods.len, SvfDesign::max_cutoff(rate));
        if mods.q_offsets[..len].iter().all(|&dq| dq == 0.0) {
            let mut hz = [0.0_f64; consts::VOICE_CHUNK];
            for (dst, &oct) in hz[..len].iter_mut().zip(&mods.cutoffs_oct[..len]) {
                *dst = clamp_cutoff(filter.cutoff_hz, oct, max_hz);
            }
            let q = filter.q.clamp(consts::MIN_Q, consts::MAX_Q);
            let mut refs = planes.each_mut().map(|p| &mut p[..len]);
            let _ = self
                .svf
                .process(&mut refs, 0..len, &hz[..len], rate, q, response);
            return;
        }
        for i in 0..len {
            let hz = clamp_cutoff(filter.cutoff_hz, mods.cutoffs_oct[i], max_hz);
            let q = (filter.q + mods.q_offsets[i]).clamp(consts::MIN_Q, consts::MAX_Q);
            let mut refs = planes.each_mut().map(|p| &mut p[i..i + 1]);
            self.svf
                .process(&mut refs, 0..1, &[hz], rate, q, response)
                .ok();
        }
    }

    fn run_biquad(
        &mut self,
        filter: VoiceFilter,
        kind: Type,
        planes: &mut [[f32; consts::VOICE_CHUNK]; consts::MAX_CHANNELS],
        (mods, rate): (&ChunkMod, NonZeroU32),
    ) {
        let Ok(fs) = Hertz::<f64>::from_hz(f64::from(rate.get())) else {
            return;
        };
        let max_hz = SvfDesign::max_cutoff(rate);
        for i in 0..mods.len {
            let hz = clamp_cutoff(filter.cutoff_hz, mods.cutoffs_oct[i], max_hz);
            let q = (filter.q + mods.q_offsets[i]).clamp(consts::MIN_Q, consts::MAX_Q);
            let key = (kind, hz.to_bits(), q.to_bits(), rate.get());
            if self.cached_biquad != Some(key)
                && let Ok(fc) = Hertz::<f64>::from_hz(hz)
                && let Ok(coeffs) = Coefficients::<f64>::from_params(kind, fs, fc, q)
                && self.biquad.retune(0, coeffs).is_ok()
            {
                self.cached_biquad = Some(key);
            }
            let mut refs = planes.each_mut().map(|p| &mut p[i..i + 1]);
            let _ = self.biquad.process(&mut refs, 0..1);
        }
    }
}

fn clamp_cutoff(base_hz: f64, octaves: f64, max_hz: f64) -> f64 {
    let shifted = if octaves == 0.0 {
        base_hz
    } else {
        base_hz * octaves.exp2()
    };
    shifted.clamp(consts::MIN_CUTOFF_HZ, max_hz.max(consts::MIN_CUTOFF_HZ))
}
