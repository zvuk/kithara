//! Ordered signal-path observation and a pure playback verdict.
//!
//! The observer consumes published facts. It does not scan `PCM`.
//! It does not own a second quantizer. Missing facts stay absent.

use kithara_signal::{ChannelLayout, SampleDomain};
use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};

use crate::StretchBackendKind;

/// Where the encoded stream enters playback.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportOrigin {
    /// Local file on disk.
    Local,
    /// Remote progressive file.
    RemoteProgressive,
    /// `HLS` origin. The owner publishes the variant index and bitrate.
    Hls {
        /// `true` when adaptive selection is active.
        adaptive: bool,
    },
    /// Cached representation of a prior fetch.
    Cached,
}

/// How the host opens the output device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutputMode {
    /// Shared operating-system mixer.
    SharedMixer,
    /// Exclusive direct device path.
    ExclusiveDirect,
}

/// Published `PCM` domain and storage width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmRepresentation {
    /// Numeric domain of the representation.
    pub domain: SampleDomain,
    /// Storage width in bits.
    pub bit_depth: u16,
}

/// Published preservation across all stores and adapter hops in a stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConversionPreservation {
    /// All stage hops preserve the original source domain, including the return hop.
    Exact,
    /// At least one stage hop discards source precision.
    PrecisionLoss,
}

/// Dither that a stage applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AppliedDither {
    /// The stage applies no dither.
    None,
    /// The stage applies `TPDF` dither.
    Tpdf,
}

/// Evidence retained for one processing stage.
///
/// Absent fields stay `None`. A wider accumulator is not a `PCM` store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StageEvidence {
    /// Selected graph representation.
    pub graph: Option<PcmRepresentation>,
    /// Cached `PCM` representation when a cache stores decoded samples.
    pub cache: Option<PcmRepresentation>,
    /// Working arithmetic accumulator, distinct from graph `PCM`.
    pub accumulator: Option<PcmRepresentation>,
    /// Actual external processor port format.
    pub external_port: Option<PcmRepresentation>,
    /// Format returned from that external port.
    pub return_format: Option<PcmRepresentation>,
    /// Significant bits still present at this stage.
    pub significant_bits: Option<u16>,
    /// Preservation across all stores, cache pages and adapter hops in this stage.
    pub conversion: Option<ConversionPreservation>,
    /// Dither that this stage applies.
    pub dither: Option<AppliedDither>,
}

/// Evidence for the seven processing stages in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathEvidence {
    /// Transport and codec evidence.
    pub transport: StageEvidence,
    /// Loudness trim evidence.
    pub loudness: StageEvidence,
    /// Time-stretch and keylock evidence.
    pub stretch: StageEvidence,
    /// Equalizer and effects evidence.
    pub eq_fx: StageEvidence,
    /// Limiter and crossfade evidence.
    pub dynamics: StageEvidence,
    /// Software and system resampler evidence.
    pub resampling: StageEvidence,
    /// Output device evidence.
    pub output: StageEvidence,
}

/// One software resampler observation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResamplerStage {
    /// Input sample rate in hertz when known.
    pub input_rate_hz: Option<u32>,
    /// Output sample rate in hertz when known.
    pub output_rate_hz: Option<u32>,
    /// Bypass flag when known.
    pub bypassed: Option<bool>,
}

/// Negotiated output device facts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceStage {
    /// Device name when the host publishes it.
    pub name: Option<String>,
    /// Device sample rate in hertz when known.
    pub sample_rate_hz: Option<u32>,
    /// Block size in frames when known.
    pub block_frames: Option<u32>,
    /// Channel count when known.
    pub channels: Option<u16>,
    /// Channel order when known.
    pub layout: Option<ChannelLayout>,
    /// Negotiated device sample format when known.
    pub sample_format: Option<PcmRepresentation>,
    /// Shared mixer or exclusive direct mode.
    pub mode: OutputMode,
}

/// Plain inputs for snapshot construction and [`verdict`].
#[derive(Clone, Debug, PartialEq)]
pub struct PathInputs {
    /// Transport origin.
    pub transport: TransportOrigin,
    /// Encoded media facts from `kithara-stream`.
    pub media: MediaInfo,
    /// Source significant bits. This is not container width.
    pub source_bit_depth: Option<u16>,
    /// Source bitrate in kilobits per second when known.
    pub source_bitrate_kbps: Option<u32>,
    /// Source `PCM` representation when known.
    pub source_format: Option<PcmRepresentation>,
    /// Source channel order when known.
    pub source_layout: Option<ChannelLayout>,
    /// Applied loudness trim in decibels. Zero means bypassed.
    pub loudness_trim_db: Option<f32>,
    /// Playback speed. `1.0` is unity.
    pub speed: f32,
    /// Keylock is active.
    pub keylock: bool,
    /// Time-stretch is active.
    pub stretch_active: bool,
    /// Stretch backend when known.
    pub stretch_backend: Option<StretchBackendKind>,
    /// Equalizer processing is active.
    pub eq_active: bool,
    /// Effects processing is active.
    pub fx_active: bool,
    /// Limiter gain reduction is active.
    pub limiter_active: bool,
    /// Crossfade is active.
    pub crossfade_active: bool,
    /// Decoder resampler when known.
    pub decoder_resampler: Option<ResamplerStage>,
    /// Playback resampler when known.
    pub playback_resampler: Option<ResamplerStage>,
    /// Operating-system resampler flag when known.
    pub os_resampler_active: Option<bool>,
    /// Output device facts.
    pub device: DeviceStage,
    /// Per-stage representation, conversion and dither evidence.
    pub evidence: PathEvidence,
}

/// Processing stage identity in fixed playback order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathStage {
    /// Transport and codec.
    TransportAndCodec,
    /// Loudness trim.
    LoudnessTrim,
    /// Time-stretch and keylock.
    TimeStretch,
    /// Equalizer and effects.
    EqAndFx,
    /// Limiter and crossfade.
    DynamicsAndMix,
    /// Software and system resamplers.
    Resampling,
    /// Output device or `DAC`.
    OutputDevice,
}

/// One observed stage in processing order.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SignalPathStage {
    /// Transport and codec.
    TransportAndCodec {
        /// Stream origin.
        origin: TransportOrigin,
        /// Active variant index from `MediaInfo` when known.
        variant_index: Option<u32>,
        /// Container when known.
        container: Option<ContainerFormat>,
        /// Codec when known.
        codec: Option<AudioCodec>,
        /// Source sample rate in hertz when known.
        sample_rate_hz: Option<u32>,
        /// Source channel count when known.
        channels: Option<u16>,
        /// Lossless flag when the codec is known.
        lossless: Option<bool>,
        /// Source bitrate in kilobits per second when known.
        bitrate_kbps: Option<u32>,
        /// Source significant bits. This is not container width.
        source_bit_depth: Option<u16>,
        /// Source `PCM` representation when known.
        source_format: Option<PcmRepresentation>,
        /// Source channel order when known.
        source_layout: Option<ChannelLayout>,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Loudness trim.
    LoudnessTrim {
        /// Applied gain in decibels when known.
        gain_db: Option<f32>,
        /// Bypass flag when trim is known.
        bypassed: Option<bool>,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Time-stretch and keylock.
    TimeStretch {
        /// Playback speed.
        speed: f32,
        /// Keylock is active.
        keylock: bool,
        /// Stretch backend when known.
        backend: Option<StretchBackendKind>,
        /// Bypass flag. `Some(false)` when keylock or stretch is active.
        /// `Some(true)` when speed is finite unity and both flags are off.
        /// `None` when speed is not finite and both flags are off.
        bypassed: Option<bool>,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Equalizer and effects.
    EqAndFx {
        /// Equalizer processing is active.
        eq_active: bool,
        /// Effects processing is active.
        fx_active: bool,
        /// Equalizer and effects leave the signal unchanged.
        bypassed: bool,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Limiter and crossfade.
    DynamicsAndMix {
        /// Limiter gain reduction is active.
        limiter_active: bool,
        /// Crossfade is active.
        crossfade_active: bool,
        /// Limiter and crossfade leave the signal unchanged.
        bypassed: bool,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Software and system resamplers.
    Resampling {
        /// Decoder resampler when known.
        decoder_resampler: Option<ResamplerStage>,
        /// Playback resampler when known.
        playback_resampler: Option<ResamplerStage>,
        /// Operating-system resampler flag when known.
        os_resampler_active: Option<bool>,
        /// Bypass flag. `Some(false)` when a rate conversion is known.
        /// `Some(true)` when every resampler fact proves bypass. `None` otherwise.
        bypassed: Option<bool>,
        /// Representation, conversion and dither evidence.
        evidence: StageEvidence,
    },
    /// Output device or `DAC`, with applied output evidence.
    OutputDevice(DeviceStage, StageEvidence),
}

/// Known alteration in processing order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AlterationReason {
    /// The codec is lossy.
    LossyCodec,
    /// A stage discards source precision.
    PrecisionReduction {
        /// Stage that owns the reduction.
        stage: PathStage,
    },
    /// Loudness trim is non-zero.
    LoudnessNormalization,
    /// Speed, stretch or keylock is active.
    TimeStretchOrKeylock,
    /// Equalizer or effects are active.
    EqOrEffects,
    /// Limiter or crossfade is active.
    LimiterOrCrossfade,
    /// A resampler is active or rates differ.
    SampleRateConversion,
    /// A stage applies `TPDF` dither.
    AppliedDither {
        /// Stage that applies dither.
        stage: PathStage,
    },
    /// Source and device channel count or channel order differ.
    ChannelOrderChange,
}

/// Classification of the observed playback path.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignalPathVerdict {
    /// Exclusive lossless sample-preserving playback.
    BitPerfect,
    /// Transparent playback through a shared mixer.
    Shared,
    /// One or more known alterations in stage order.
    Altered(Vec<AlterationReason>),
}

/// Ordered read-only signal-path snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalPathSnapshot {
    /// Stages in fixed processing order.
    pub stages: Vec<SignalPathStage>,
    /// Verdict, or `None` when exclusive evidence is incomplete or inconsistent.
    pub verdict: Option<SignalPathVerdict>,
}

/// Build the ordered snapshot from published inputs.
impl From<&PathInputs> for SignalPathSnapshot {
    fn from(inputs: &PathInputs) -> Self {
        Self {
            stages: stages(inputs),
            verdict: verdict(inputs),
        }
    }
}

/// Classify published path inputs.
///
/// Known alterations win. A transparent shared mixer stays [`SignalPathVerdict::Shared`].
/// Exclusive [`SignalPathVerdict::BitPerfect`] needs affirmative preservation.
/// Incomplete or inconsistent exclusive evidence returns `None`.
#[must_use]
pub fn verdict(inputs: &PathInputs) -> Option<SignalPathVerdict> {
    let reasons = alteration_reasons(inputs);
    if !reasons.is_empty() {
        return Some(SignalPathVerdict::Altered(reasons));
    }
    if inputs.device.mode == OutputMode::SharedMixer {
        return Some(SignalPathVerdict::Shared);
    }
    if exclusive_bit_perfect(inputs) {
        Some(SignalPathVerdict::BitPerfect)
    } else {
        None
    }
}

fn stages(inputs: &PathInputs) -> Vec<SignalPathStage> {
    vec![
        SignalPathStage::TransportAndCodec {
            origin: inputs.transport.clone(),
            variant_index: inputs.media.variant_index,
            container: inputs.media.container,
            codec: inputs.media.codec,
            sample_rate_hz: inputs.media.sample_rate,
            channels: inputs.media.channels,
            lossless: inputs.media.codec.map(codec_is_lossless),
            bitrate_kbps: inputs.source_bitrate_kbps,
            source_bit_depth: inputs.source_bit_depth,
            source_format: inputs.source_format,
            source_layout: inputs.source_layout,
            evidence: inputs.evidence.transport,
        },
        SignalPathStage::LoudnessTrim {
            gain_db: inputs.loudness_trim_db,
            bypassed: trim_bypassed(inputs.loudness_trim_db),
            evidence: inputs.evidence.loudness,
        },
        SignalPathStage::TimeStretch {
            speed: inputs.speed,
            keylock: inputs.keylock,
            backend: inputs.stretch_backend,
            bypassed: stretch_bypassed(inputs),
            evidence: inputs.evidence.stretch,
        },
        SignalPathStage::EqAndFx {
            eq_active: inputs.eq_active,
            fx_active: inputs.fx_active,
            bypassed: !inputs.eq_active && !inputs.fx_active,
            evidence: inputs.evidence.eq_fx,
        },
        SignalPathStage::DynamicsAndMix {
            limiter_active: inputs.limiter_active,
            crossfade_active: inputs.crossfade_active,
            bypassed: !inputs.limiter_active && !inputs.crossfade_active,
            evidence: inputs.evidence.dynamics,
        },
        SignalPathStage::Resampling {
            decoder_resampler: inputs.decoder_resampler,
            playback_resampler: inputs.playback_resampler,
            os_resampler_active: inputs.os_resampler_active,
            bypassed: resampling_bypassed(inputs),
            evidence: inputs.evidence.resampling,
        },
        SignalPathStage::OutputDevice(inputs.device.clone(), inputs.evidence.output),
    ]
}

fn alteration_reasons(inputs: &PathInputs) -> Vec<AlterationReason> {
    let mut reasons: Vec<AlterationReason> = Vec::new();
    let precision_losses = precision_losses(inputs);
    if inputs
        .media
        .codec
        .is_some_and(|codec| !codec_is_lossless(codec))
    {
        reasons.push(AlterationReason::LossyCodec);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::TransportAndCodec,
        inputs.evidence.transport,
        precision_losses[0],
    );
    if trim_alters(inputs.loudness_trim_db) {
        reasons.push(AlterationReason::LoudnessNormalization);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::LoudnessTrim,
        inputs.evidence.loudness,
        precision_losses[1],
    );
    if stretch_alters(inputs) {
        reasons.push(AlterationReason::TimeStretchOrKeylock);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::TimeStretch,
        inputs.evidence.stretch,
        precision_losses[2],
    );
    if inputs.eq_active || inputs.fx_active {
        reasons.push(AlterationReason::EqOrEffects);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::EqAndFx,
        inputs.evidence.eq_fx,
        precision_losses[3],
    );
    if inputs.limiter_active || inputs.crossfade_active {
        reasons.push(AlterationReason::LimiterOrCrossfade);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::DynamicsAndMix,
        inputs.evidence.dynamics,
        precision_losses[4],
    );
    if sample_rate_converted(inputs) {
        reasons.push(AlterationReason::SampleRateConversion);
    }
    push_stage_facts(
        &mut reasons,
        PathStage::Resampling,
        inputs.evidence.resampling,
        precision_losses[5],
    );
    push_stage_facts(
        &mut reasons,
        PathStage::OutputDevice,
        inputs.evidence.output,
        precision_losses[6],
    );
    if channel_order_changed(inputs) {
        reasons.push(AlterationReason::ChannelOrderChange);
    }
    reasons
}

fn push_stage_facts(
    reasons: &mut Vec<AlterationReason>,
    stage: PathStage,
    evidence: StageEvidence,
    precision_loss: bool,
) {
    if evidence.dither == Some(AppliedDither::Tpdf) {
        reasons.push(AlterationReason::AppliedDither { stage });
    }
    if precision_loss || evidence.conversion == Some(ConversionPreservation::PrecisionLoss) {
        reasons.push(AlterationReason::PrecisionReduction { stage });
    }
}

/// Returns storage capacity in bits. It does not select or run a converter.
fn representation_capacity(format: PcmRepresentation) -> Option<u16> {
    match format.domain {
        SampleDomain::SignedInt | SampleDomain::UnsignedInt => Some(format.bit_depth),
        SampleDomain::Float => match format.bit_depth {
            32 => Some(24),
            64 => Some(53),
            _ => None,
        },
    }
}

fn precision_losses(inputs: &PathInputs) -> [bool; 7] {
    let mut bits = inputs.source_bit_depth.filter(|bits| *bits > 0);
    let mut losses = [false; 7];
    for (index, evidence) in stage_list(inputs).into_iter().enumerate() {
        let capacity = [
            if index == 0 {
                inputs.source_format
            } else {
                None
            },
            evidence.graph,
            evidence.cache,
            evidence.external_port,
            evidence.return_format,
            if index == 6 {
                inputs.device.sample_format
            } else {
                None
            },
        ]
        .into_iter()
        .flatten()
        .filter_map(representation_capacity)
        .chain(evidence.significant_bits)
        .min();
        match (bits, capacity) {
            (Some(before), Some(after)) => {
                losses[index] = before > after;
                bits = Some(before.min(after));
            }
            (None, Some(after)) => {
                if let Some(claimed) = evidence.significant_bits {
                    losses[index] = claimed > after;
                    bits = Some(claimed.min(after));
                }
            }
            _ => {}
        }
    }
    losses
}

fn exclusive_bit_perfect(inputs: &PathInputs) -> bool {
    if inputs.device.mode != OutputMode::ExclusiveDirect {
        return false;
    }
    let Some(source_bits) = inputs.source_bit_depth.filter(|bits| *bits > 0) else {
        return false;
    };
    source_preserved(inputs, source_bits)
        && processing_bypassed(inputs)
        && routing_exact(inputs)
        && exclusive_hops_exact(inputs, source_bits)
}

/// Lossless source, source capacity and a device in the source domain.
fn source_preserved(inputs: &PathInputs, source_bits: u16) -> bool {
    inputs.media.codec.is_some_and(codec_is_lossless)
        && inputs
            .source_format
            .and_then(representation_capacity)
            .is_some_and(|capacity| capacity >= source_bits)
        && inputs.source_format.map(|format| format.domain)
            == inputs.device.sample_format.map(|format| format.domain)
}

/// Trim, stretch, equalizer, effects, limiter and crossfade leave the signal unchanged.
fn processing_bypassed(inputs: &PathInputs) -> bool {
    trim_bypassed(inputs.loudness_trim_db) == Some(true)
        && stretch_bypassed(inputs) == Some(true)
        && !inputs.eq_active
        && !inputs.fx_active
        && !inputs.limiter_active
        && !inputs.crossfade_active
}

/// Rates, channels, layouts and resampler geometry prove an untouched route.
fn routing_exact(inputs: &PathInputs) -> bool {
    rates_match(inputs)
        && channels_match(inputs)
        && layouts_match(inputs)
        && resampling_bypassed(inputs) == Some(true)
        && !(inputs.transport == TransportOrigin::Cached
            && inputs.evidence.transport.cache.is_none())
}

/// Every hop proves exact undithered preservation of all source bits.
fn exclusive_hops_exact(inputs: &PathInputs, source_bits: u16) -> bool {
    inputs.device.sample_format.is_some()
        && stage_list(inputs)
            .into_iter()
            .enumerate()
            .all(|(index, evidence)| {
                evidence.significant_bits == Some(source_bits)
                    && evidence.conversion == Some(ConversionPreservation::Exact)
                    && evidence.graph.is_some()
                    && evidence.dither == Some(AppliedDither::None)
                    && evidence.external_port.is_some() == evidence.return_format.is_some()
                    && evidence.accumulator.is_none_or(|format| {
                        representation_capacity(format)
                            .is_some_and(|capacity| capacity >= source_bits)
                    })
                    && [
                        evidence.graph,
                        evidence.cache,
                        evidence.external_port,
                        evidence.return_format,
                        if index == 6 {
                            inputs.device.sample_format
                        } else {
                            None
                        },
                    ]
                    .into_iter()
                    .flatten()
                    .all(|format| {
                        representation_capacity(format)
                            .is_some_and(|capacity| capacity >= source_bits)
                    })
            })
}

fn stage_list(inputs: &PathInputs) -> [StageEvidence; 7] {
    [
        inputs.evidence.transport,
        inputs.evidence.loudness,
        inputs.evidence.stretch,
        inputs.evidence.eq_fx,
        inputs.evidence.dynamics,
        inputs.evidence.resampling,
        inputs.evidence.output,
    ]
}

fn codec_is_lossless(codec: AudioCodec) -> bool {
    matches!(
        codec,
        AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Pcm | AudioCodec::Ape
    )
}

fn trim_is_zero(gain_db: f32) -> bool {
    gain_db.abs().total_cmp(&0.0).is_eq()
}

/// Bypass state for a published trim. `None` when the trim is absent or not finite.
fn trim_bypassed(gain_db: Option<f32>) -> Option<bool> {
    gain_db.filter(|gain| gain.is_finite()).map(trim_is_zero)
}

fn trim_alters(gain_db: Option<f32>) -> bool {
    trim_bypassed(gain_db) == Some(false)
}

/// Bypass state for stretch. `None` when speed is not finite and no active flag is set.
fn stretch_bypassed(inputs: &PathInputs) -> Option<bool> {
    if inputs.keylock || inputs.stretch_active {
        Some(false)
    } else if !inputs.speed.is_finite() {
        None
    } else {
        Some(inputs.speed.total_cmp(&1.0).is_eq())
    }
}

/// A known active stretch fact. An unknown speed alone does not alter.
fn stretch_alters(inputs: &PathInputs) -> bool {
    stretch_bypassed(inputs) == Some(false)
}

fn sample_rate_converted(inputs: &PathInputs) -> bool {
    resampler_active(inputs.decoder_resampler)
        || resampler_active(inputs.playback_resampler)
        || inputs.os_resampler_active == Some(true)
        || rates_known_mismatch(inputs)
}

fn resampler_active(stage: Option<ResamplerStage>) -> bool {
    stage.is_some_and(|stage| {
        stage.bypassed == Some(false)
            || matches!(
                (stage.input_rate_hz, stage.output_rate_hz),
                (Some(input), Some(output)) if input > 0 && output > 0 && input != output
            )
    })
}

fn rates_known_mismatch(inputs: &PathInputs) -> bool {
    match (inputs.media.sample_rate, inputs.device.sample_rate_hz) {
        (Some(source), Some(device)) => source > 0 && device > 0 && source != device,
        _ => false,
    }
}

fn rates_match(inputs: &PathInputs) -> bool {
    match (inputs.media.sample_rate, inputs.device.sample_rate_hz) {
        (Some(source), Some(device)) => source > 0 && source == device,
        _ => false,
    }
}

/// Published channel count. An explicit non-positive count stays unknown.
fn published_channel_count(explicit: Option<u16>, layout: Option<ChannelLayout>) -> Option<u16> {
    explicit.map_or_else(
        || {
            layout
                .map(ChannelLayout::channels)
                .filter(|count| *count > 0)
        },
        |count| (count > 0).then_some(count),
    )
}

fn channels_match(inputs: &PathInputs) -> bool {
    match (
        published_channel_count(inputs.media.channels, inputs.source_layout),
        published_channel_count(inputs.device.channels, inputs.device.layout),
    ) {
        (Some(source), Some(device)) => source == device,
        _ => false,
    }
}

fn layouts_match(inputs: &PathInputs) -> bool {
    match (inputs.source_layout, inputs.device.layout) {
        (Some(source), Some(device)) => {
            source == device
                && source.speakers().is_some()
                && inputs
                    .media
                    .channels
                    .is_none_or(|count| count == source.channels())
                && inputs
                    .device
                    .channels
                    .is_none_or(|count| count == device.channels())
        }
        _ => false,
    }
}

fn channel_order_changed(inputs: &PathInputs) -> bool {
    if matches!(
        (
            published_channel_count(inputs.media.channels, inputs.source_layout),
            published_channel_count(inputs.device.channels, inputs.device.layout),
        ),
        (Some(source), Some(device)) if source != device
    ) {
        return true;
    }
    match (
        inputs.source_layout.and_then(ChannelLayout::speakers),
        inputs.device.layout.and_then(ChannelLayout::speakers),
    ) {
        (Some(source), Some(device)) => source != device,
        _ => false,
    }
}

fn resampler_rates_match(inputs: &PathInputs) -> bool {
    [inputs.decoder_resampler, inputs.playback_resampler]
        .into_iter()
        .flatten()
        .all(|stage| {
            stage.input_rate_hz.is_some()
                && stage.input_rate_hz == inputs.media.sample_rate
                && stage.output_rate_hz == inputs.device.sample_rate_hz
        })
}

fn resampling_bypassed(inputs: &PathInputs) -> Option<bool> {
    if sample_rate_converted(inputs) {
        return Some(false);
    }
    if inputs
        .decoder_resampler
        .is_none_or(|stage| stage.bypassed != Some(true))
        || inputs
            .playback_resampler
            .is_none_or(|stage| stage.bypassed != Some(true))
        || inputs.os_resampler_active.is_none()
        || inputs.media.sample_rate.is_none_or(|rate| rate == 0)
        || inputs.device.sample_rate_hz.is_none_or(|rate| rate == 0)
        || !resampler_rates_match(inputs)
    {
        return None;
    }
    Some(true)
}

#[cfg(test)]
mod tests {
    use kithara_signal::ChannelLayout;
    use kithara_stream::{AudioCodec, ContainerFormat, MediaInfo};
    use kithara_test_utils::kithara;

    use self::consts::{F32, F64, I16, I24, I32, I64};
    use super::*;

    mod consts {
        use kithara_signal::SampleDomain;

        use crate::signal_path::PcmRepresentation;

        pub(super) const I16: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 16,
        };
        pub(super) const I24: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 24,
        };
        pub(super) const I32: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 32,
        };
        pub(super) const I64: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 64,
        };
        pub(super) const F32: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::Float,
            bit_depth: 32,
        };
        pub(super) const F64: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::Float,
            bit_depth: 64,
        };
    }

    fn exact_evidence(graph: PcmRepresentation, bits: u16) -> StageEvidence {
        StageEvidence {
            graph: Some(graph),
            significant_bits: Some(bits),
            conversion: Some(ConversionPreservation::Exact),
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        }
    }

    fn exclusive_pcm16() -> PathInputs {
        let graph = exact_evidence(F32, 16);
        PathInputs {
            transport: TransportOrigin::Local,
            media: MediaInfo::builder()
                .codec(AudioCodec::Pcm)
                .container(ContainerFormat::Wav)
                .sample_rate(48_000)
                .channels(2)
                .build(),
            source_bit_depth: Some(16),
            source_bitrate_kbps: None,
            source_format: Some(I16),
            source_layout: Some(ChannelLayout::STEREO),
            loudness_trim_db: Some(0.0),
            speed: 1.0,
            keylock: false,
            stretch_active: false,
            stretch_backend: None,
            eq_active: false,
            fx_active: false,
            limiter_active: false,
            crossfade_active: false,
            decoder_resampler: Some(ResamplerStage {
                input_rate_hz: Some(48_000),
                output_rate_hz: Some(48_000),
                bypassed: Some(true),
            }),
            playback_resampler: Some(ResamplerStage {
                input_rate_hz: Some(48_000),
                output_rate_hz: Some(48_000),
                bypassed: Some(true),
            }),
            os_resampler_active: Some(false),
            device: DeviceStage {
                name: Some("exclusive".to_owned()),
                sample_rate_hz: Some(48_000),
                block_frames: Some(256),
                channels: Some(2),
                layout: Some(ChannelLayout::STEREO),
                sample_format: Some(I16),
                mode: OutputMode::ExclusiveDirect,
            },
            evidence: PathEvidence {
                transport: graph,
                loudness: graph,
                stretch: graph,
                eq_fx: graph,
                dynamics: graph,
                resampling: graph,
                output: StageEvidence {
                    graph: Some(F32),
                    significant_bits: Some(16),
                    conversion: Some(ConversionPreservation::Exact),
                    dither: Some(AppliedDither::None),
                    ..StageEvidence::default()
                },
            },
        }
    }

    fn shared_transparent() -> PathInputs {
        let mut inputs = exclusive_pcm16();
        inputs.device.mode = OutputMode::SharedMixer;
        inputs.device.sample_format = Some(I24);
        inputs.media.codec = Some(AudioCodec::Flac);
        inputs.media.container = Some(ContainerFormat::Flac);
        inputs
    }

    fn reasons(inputs: &PathInputs) -> Vec<AlterationReason> {
        alteration_reasons(inputs)
    }

    #[kithara::test]
    fn stages_follow_fixed_processing_order() {
        let mut inputs = exclusive_pcm16();
        inputs.media.codec = Some(AudioCodec::Flac);
        inputs.media.container = Some(ContainerFormat::Flac);
        inputs.media.sample_rate = Some(44_100);
        inputs.eq_active = true;
        inputs.device.sample_rate_hz = Some(48_000);
        inputs.playback_resampler = Some(ResamplerStage {
            input_rate_hz: Some(44_100),
            output_rate_hz: Some(48_000),
            bypassed: Some(false),
        });
        let snapshot = SignalPathSnapshot::from(&inputs);
        assert_eq!(snapshot.stages.len(), 7);
        assert!(matches!(
            &snapshot.stages[0],
            SignalPathStage::TransportAndCodec {
                codec: Some(AudioCodec::Flac),
                container: Some(ContainerFormat::Flac),
                sample_rate_hz: Some(44_100),
                lossless: Some(true),
                ..
            }
        ));
        assert!(matches!(
            snapshot.stages[1],
            SignalPathStage::LoudnessTrim {
                bypassed: Some(true),
                ..
            }
        ));
        assert!(matches!(
            snapshot.stages[2],
            SignalPathStage::TimeStretch {
                bypassed: Some(true),
                ..
            }
        ));
        assert!(matches!(
            snapshot.stages[3],
            SignalPathStage::EqAndFx {
                eq_active: true,
                bypassed: false,
                ..
            }
        ));
        assert!(matches!(
            snapshot.stages[4],
            SignalPathStage::DynamicsAndMix { bypassed: true, .. }
        ));
        assert!(matches!(
            &snapshot.stages[5],
            SignalPathStage::Resampling {
                playback_resampler: Some(ResamplerStage {
                    input_rate_hz: Some(44_100),
                    output_rate_hz: Some(48_000),
                    bypassed: Some(false),
                }),
                bypassed: Some(false),
                ..
            }
        ));
        match &snapshot.stages[6] {
            SignalPathStage::OutputDevice(device, _) => {
                assert_eq!(device.sample_rate_hz, Some(48_000));
            }
            other => panic!("unexpected output stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn hls_transport_keeps_variant_bitrate_container_and_codec() {
        let mut inputs = shared_transparent();
        inputs.transport = TransportOrigin::Hls { adaptive: true };
        inputs.media.variant_index = Some(2);
        inputs.source_bitrate_kbps = Some(320);
        inputs.media.codec = Some(AudioCodec::AacLc);
        inputs.media.container = Some(ContainerFormat::Fmp4);
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[0] {
            SignalPathStage::TransportAndCodec {
                origin: TransportOrigin::Hls { adaptive: true },
                variant_index: Some(2),
                container: Some(ContainerFormat::Fmp4),
                codec: Some(AudioCodec::AacLc),
                bitrate_kbps: Some(320),
                lossless: Some(false),
                ..
            } => {}
            other => panic!("unexpected transport stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn transport_snapshot_keeps_source_precision_and_layout() {
        for (bits, format, layout) in [
            (Some(16), Some(I24), Some(ChannelLayout::MONO)),
            (Some(24), Some(F32), Some(ChannelLayout::STEREO)),
            (None, None, None),
        ] {
            let mut inputs = exclusive_pcm16();
            inputs.source_bit_depth = bits;
            inputs.source_format = format;
            inputs.source_layout = layout;
            let snapshot = SignalPathSnapshot::from(&inputs);
            match &snapshot.stages[0] {
                SignalPathStage::TransportAndCodec {
                    source_bit_depth,
                    source_format,
                    source_layout,
                    evidence,
                    ..
                } => {
                    assert_eq!(*source_bit_depth, inputs.source_bit_depth);
                    assert_eq!(*source_format, inputs.source_format);
                    assert_eq!(*source_layout, inputs.source_layout);
                    assert_eq!(*evidence, inputs.evidence.transport);
                }
                other => panic!("unexpected transport stage: {other:?}"),
            }
        }
    }

    #[kithara::test]
    fn absent_transport_facts_stay_absent() {
        let mut inputs = exclusive_pcm16();
        inputs.media = MediaInfo::default();
        inputs.source_bitrate_kbps = None;
        inputs.stretch_backend = None;
        inputs.device.name = None;
        inputs.device.block_frames = None;
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[0] {
            SignalPathStage::TransportAndCodec {
                container: None,
                codec: None,
                sample_rate_hz: None,
                channels: None,
                lossless: None,
                bitrate_kbps: None,
                ..
            } => {}
            other => panic!("invented transport facts: {other:?}"),
        }
        match &snapshot.stages[2] {
            SignalPathStage::TimeStretch { backend: None, .. } => {}
            other => panic!("invented stretch backend: {other:?}"),
        }
        match &snapshot.stages[6] {
            SignalPathStage::OutputDevice(device, _) => {
                assert_eq!(device.name, None);
                assert_eq!(device.block_frames, None);
            }
            other => panic!("unexpected output stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn exclusive_pcm16_round_trip_is_bit_perfect() {
        assert_eq!(
            verdict(&exclusive_pcm16()),
            Some(SignalPathVerdict::BitPerfect)
        );
    }

    #[kithara::test]
    fn contradictory_stage_precision_withholds_bit_perfect() {
        let graph = StageEvidence {
            significant_bits: Some(32),
            ..exact_evidence(F32, 16)
        };
        let cache = StageEvidence {
            cache: Some(I16),
            ..exact_evidence(F32, 24)
        };
        let external_port = StageEvidence {
            external_port: Some(I16),
            return_format: Some(F32),
            ..exact_evidence(F32, 24)
        };
        let return_format = StageEvidence {
            external_port: Some(F32),
            return_format: Some(I16),
            ..exact_evidence(F32, 24)
        };
        let verdicts = [graph, cache, external_port, return_format].map(|evidence| {
            let mut inputs = exclusive_pcm16();
            inputs.evidence.eq_fx = evidence;
            let contradictory = verdict(&inputs);
            inputs.evidence.eq_fx.significant_bits = Some(16);
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
            contradictory
        });
        assert_eq!(verdicts, [None, None, None, None]);
    }

    #[kithara::test]
    fn contradictory_output_precision_withholds_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.output.significant_bits = Some(24);
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn shared_mixer_never_reports_bit_perfect() {
        assert_eq!(
            verdict(&shared_transparent()),
            Some(SignalPathVerdict::Shared)
        );
    }

    #[kithara::test]
    fn shared_float_graph_to_integer_dac_stays_shared() {
        let mut inputs = shared_transparent();
        inputs.device.sample_format = Some(I32);
        inputs.evidence.output.conversion = None;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
        inputs.device.sample_format = Some(I24);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
    }

    #[kithara::test]
    fn shared_path_with_missing_exclusive_evidence_stays_shared() {
        let mut inputs = shared_transparent();
        inputs.source_bit_depth = None;
        inputs.source_format = None;
        inputs.source_layout = None;
        inputs.evidence = PathEvidence::default();
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
    }

    #[kithara::test]
    fn lossy_codec_trim_stretch_eq_limiter_and_rate_keep_stage_order() {
        let mut inputs = shared_transparent();
        inputs.media.codec = Some(AudioCodec::Mp3);
        inputs.loudness_trim_db = Some(-0.1);
        inputs.speed = 1.25;
        inputs.eq_active = true;
        inputs.limiter_active = true;
        inputs.media.sample_rate = Some(44_100);
        inputs.device.sample_rate_hz = Some(48_000);
        assert_eq!(
            reasons(&inputs),
            vec![
                AlterationReason::LossyCodec,
                AlterationReason::LoudnessNormalization,
                AlterationReason::TimeStretchOrKeylock,
                AlterationReason::EqOrEffects,
                AlterationReason::LimiterOrCrossfade,
                AlterationReason::SampleRateConversion,
            ]
        );
    }

    #[kithara::test]
    fn inactive_requested_effects_do_not_alter() {
        let mut inputs = shared_transparent();
        inputs.stretch_backend = Some(StretchBackendKind::Signalsmith);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
        inputs.stretch_active = true;
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::TimeStretchOrKeylock]
        );
    }

    #[kithara::test]
    fn thirty_two_significant_bits_into_f32_lose_precision_on_ingress() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(32);
        inputs.source_format = Some(I32);
        inputs.evidence.loudness.significant_bits = Some(24);
        inputs.evidence.stretch.significant_bits = Some(24);
        inputs.evidence.eq_fx.significant_bits = Some(24);
        inputs.evidence.dynamics.significant_bits = Some(24);
        inputs.evidence.resampling.significant_bits = Some(24);
        inputs.evidence.transport = StageEvidence {
            graph: Some(F32),
            significant_bits: Some(32),
            conversion: None,
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        };
        inputs.evidence.output.significant_bits = Some(24);
        inputs.device.sample_format = Some(I32);
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
    }

    #[kithara::test]
    fn twenty_four_to_sixteen_reduction_is_output_loss() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(24);
        inputs.source_format = Some(I24);
        inputs.evidence.loudness.significant_bits = Some(24);
        inputs.evidence.stretch.significant_bits = Some(24);
        inputs.evidence.eq_fx.significant_bits = Some(24);
        inputs.evidence.dynamics.significant_bits = Some(24);
        inputs.evidence.resampling.significant_bits = Some(24);
        inputs.evidence.transport.significant_bits = Some(24);
        inputs.evidence.output = StageEvidence {
            graph: Some(F32),
            significant_bits: Some(24),
            conversion: None,
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        };
        inputs.device.sample_format = Some(I16);
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::OutputDevice,
            }]
        );
    }

    #[kithara::test]
    fn ingress_loss_applied_tpdf_and_output_reduction_keep_order() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(32);
        inputs.source_format = Some(I32);
        inputs.evidence.loudness.significant_bits = Some(24);
        inputs.evidence.stretch.significant_bits = Some(24);
        inputs.evidence.eq_fx.significant_bits = Some(24);
        inputs.evidence.dynamics.significant_bits = Some(24);
        inputs.evidence.resampling.significant_bits = Some(24);
        inputs.evidence.transport.graph = Some(F32);
        inputs.evidence.transport.significant_bits = Some(32);
        inputs.evidence.transport.conversion = Some(ConversionPreservation::PrecisionLoss);
        inputs.evidence.output = StageEvidence {
            graph: Some(F32),
            significant_bits: Some(24),
            conversion: Some(ConversionPreservation::PrecisionLoss),
            dither: Some(AppliedDither::Tpdf),
            ..StageEvidence::default()
        };
        inputs.device.sample_format = Some(I16);
        assert_eq!(
            reasons(&inputs),
            vec![
                AlterationReason::PrecisionReduction {
                    stage: PathStage::TransportAndCodec,
                },
                AlterationReason::AppliedDither {
                    stage: PathStage::OutputDevice,
                },
                AlterationReason::PrecisionReduction {
                    stage: PathStage::OutputDevice,
                },
            ]
        );
    }

    #[kithara::test]
    fn native_i64_bypass_without_float_is_exact() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(64);
        inputs.source_format = Some(I64);
        inputs.device.sample_format = Some(I64);
        let native = exact_evidence(I64, 64);
        inputs.evidence = PathEvidence {
            transport: native,
            loudness: native,
            stretch: native,
            eq_fx: native,
            dynamics: native,
            resampling: native,
            output: native,
        };
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[0] {
            SignalPathStage::TransportAndCodec { evidence, .. } => {
                assert_eq!(evidence.graph, Some(I64));
            }
            other => panic!("unexpected transport stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn external_f32_port_on_i64_graph_names_loss_and_return_format() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(64);
        inputs.source_format = Some(I64);
        inputs.device.sample_format = Some(I64);
        let native = exact_evidence(I64, 64);
        inputs.evidence = PathEvidence {
            transport: native,
            loudness: native,
            stretch: native,
            eq_fx: StageEvidence {
                graph: Some(I64),
                cache: None,
                accumulator: Some(I64),
                external_port: Some(F32),
                return_format: Some(I64),
                significant_bits: Some(64),
                conversion: Some(ConversionPreservation::Exact),
                dither: Some(AppliedDither::None),
            },
            dynamics: native,
            resampling: native,
            output: native,
        };
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::EqAndFx,
            }]
        );
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[3] {
            SignalPathStage::EqAndFx { evidence, .. } => {
                assert_eq!(evidence.external_port, Some(F32));
                assert_eq!(evidence.return_format, Some(I64));
            }
            other => panic!("unexpected eq stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn wider_accumulator_alone_stays_transparent() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.eq_fx.accumulator = Some(F64);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[3] {
            SignalPathStage::EqAndFx { evidence, .. } => {
                assert_eq!(evidence.graph, Some(F32));
                assert_eq!(evidence.accumulator, Some(F64));
            }
            other => panic!("unexpected eq stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn missing_exclusive_precision_withholds_the_verdict() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = None;
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn missing_exclusive_conversion_evidence_withholds_the_verdict() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.output.conversion = None;
        inputs.evidence.transport.conversion = None;
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn route_change_that_clears_facts_withholds_exclusive_verdict() {
        let mut inputs = exclusive_pcm16();
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        inputs.device.sample_format = None;
        inputs.device.layout = None;
        inputs.evidence.output = StageEvidence::default();
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn matching_channel_order_is_required_for_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.device.layout = Some(ChannelLayout::MONO);
        inputs.device.channels = Some(1);
        inputs.media.channels = Some(1);
        assert_eq!(reasons(&inputs), vec![AlterationReason::ChannelOrderChange]);
        inputs.device.layout = None;
        inputs.device.channels = Some(2);
        inputs.media.channels = Some(2);
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn known_shared_alteration_overrides_shared() {
        let mut inputs = shared_transparent();
        inputs.fx_active = true;
        assert_eq!(reasons(&inputs), vec![AlterationReason::EqOrEffects]);
    }

    #[kithara::test]
    fn each_missing_stage_proof_withholds_exclusive_verdict() {
        let probes: [fn(&mut PathInputs); 7] = [
            |inputs| inputs.evidence.transport.conversion = None,
            |inputs| inputs.evidence.loudness.conversion = None,
            |inputs| inputs.evidence.stretch.conversion = None,
            |inputs| inputs.evidence.eq_fx.conversion = None,
            |inputs| inputs.evidence.dynamics.conversion = None,
            |inputs| inputs.evidence.resampling.conversion = None,
            |inputs| inputs.evidence.output.conversion = None,
        ];
        for (position, probe) in probes.into_iter().enumerate() {
            let mut inputs = exclusive_pcm16();
            probe(&mut inputs);
            assert_eq!(verdict(&inputs), None, "stage {position}");
        }
    }

    #[kithara::test]
    fn absent_resampler_observation_is_not_bypass_evidence() {
        let mut inputs = exclusive_pcm16();
        inputs.decoder_resampler = None;
        assert_eq!(verdict(&inputs), None);
        inputs = exclusive_pcm16();
        inputs.playback_resampler = None;
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn negative_zero_trim_is_bypassed() {
        let mut inputs = exclusive_pcm16();
        inputs.loudness_trim_db = Some(-0.0);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
    }

    #[kithara::test]
    fn bypass_flag_does_not_hide_resampler_rate_change() {
        let mut inputs = exclusive_pcm16();
        inputs.decoder_resampler = Some(ResamplerStage {
            input_rate_hz: Some(44_100),
            output_rate_hz: Some(48_000),
            bypassed: Some(true),
        });
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::SampleRateConversion]
        );
    }

    #[kithara::test]
    fn output_snapshot_keeps_applied_dither_and_precision() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.output.dither = Some(AppliedDither::Tpdf);
        inputs.evidence.output.conversion = Some(ConversionPreservation::PrecisionLoss);
        let snapshot = SignalPathSnapshot::from(&inputs);
        match &snapshot.stages[6] {
            SignalPathStage::OutputDevice(device, evidence) => {
                assert_eq!(device, &inputs.device);
                assert_eq!(evidence, &inputs.evidence.output);
            }
            other => panic!("unexpected output stage: {other:?}"),
        }
        assert_eq!(snapshot.verdict, verdict(&inputs));
    }

    #[kithara::test]
    fn each_codec_uses_its_known_lossless_class() {
        for codec in [
            AudioCodec::Pcm,
            AudioCodec::Flac,
            AudioCodec::Alac,
            AudioCodec::Ape,
        ] {
            let mut inputs = exclusive_pcm16();
            inputs.media.codec = Some(codec);
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        }
        for codec in [
            AudioCodec::AacLc,
            AudioCodec::AacHe,
            AudioCodec::AacHeV2,
            AudioCodec::Mp3,
            AudioCodec::Vorbis,
            AudioCodec::Opus,
            AudioCodec::Adpcm,
        ] {
            let mut inputs = exclusive_pcm16();
            inputs.media.codec = Some(codec);
            assert_eq!(reasons(&inputs), vec![AlterationReason::LossyCodec]);
        }
    }

    #[kithara::test]
    fn alteration_combinations_keep_order_on_both_routes() {
        for mode in [OutputMode::SharedMixer, OutputMode::ExclusiveDirect] {
            for mask in 0_u8..64 {
                let mut inputs = exclusive_pcm16();
                inputs.device.mode = mode;
                let mut expected = Vec::new();
                if mask & 1 != 0 {
                    inputs.media.codec = Some(AudioCodec::Mp3);
                    expected.push(AlterationReason::LossyCodec);
                }
                if mask & 2 != 0 {
                    inputs.loudness_trim_db = Some(f32::MIN_POSITIVE);
                    expected.push(AlterationReason::LoudnessNormalization);
                }
                if mask & 4 != 0 {
                    inputs.keylock = true;
                    expected.push(AlterationReason::TimeStretchOrKeylock);
                }
                if mask & 8 != 0 {
                    inputs.fx_active = true;
                    expected.push(AlterationReason::EqOrEffects);
                }
                if mask & 16 != 0 {
                    inputs.crossfade_active = true;
                    expected.push(AlterationReason::LimiterOrCrossfade);
                }
                if mask & 32 != 0 {
                    inputs.os_resampler_active = Some(true);
                    expected.push(AlterationReason::SampleRateConversion);
                }
                let expected = if expected.is_empty() {
                    if mode == OutputMode::SharedMixer {
                        SignalPathVerdict::Shared
                    } else {
                        SignalPathVerdict::BitPerfect
                    }
                } else {
                    SignalPathVerdict::Altered(expected)
                };
                assert_eq!(verdict(&inputs), Some(expected), "{mode:?}, mask {mask}");
            }
        }
    }

    #[kithara::test]
    fn missing_required_facts_withhold_only_the_exclusive_claim() {
        let probes: [fn(&mut PathInputs); 18] = [
            |inputs| inputs.media.codec = None,
            |inputs| inputs.media.sample_rate = None,
            |inputs| {
                inputs.media.channels = None;
                inputs.source_layout = None;
            },
            |inputs| inputs.source_bit_depth = None,
            |inputs| inputs.source_format = None,
            |inputs| inputs.source_layout = None,
            |inputs| inputs.loudness_trim_db = None,
            |inputs| inputs.decoder_resampler = None,
            |inputs| inputs.playback_resampler = None,
            |inputs| inputs.os_resampler_active = None,
            |inputs| inputs.device.sample_rate_hz = None,
            |inputs| {
                inputs.device.channels = None;
                inputs.device.layout = None;
            },
            |inputs| inputs.device.sample_format = None,
            |inputs| inputs.device.layout = None,
            |inputs| inputs.evidence.eq_fx.graph = None,
            |inputs| inputs.evidence.eq_fx.significant_bits = None,
            |inputs| inputs.evidence.eq_fx.dither = None,
            |inputs| {
                inputs.evidence.eq_fx.external_port = Some(F32);
                inputs.evidence.eq_fx.return_format = None;
            },
        ];
        for (position, probe) in probes.into_iter().enumerate() {
            let mut inputs = exclusive_pcm16();
            probe(&mut inputs);
            assert_eq!(verdict(&inputs), None, "missing fact {position}");
            inputs.device.mode = OutputMode::SharedMixer;
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
            inputs.eq_active = true;
            assert_eq!(reasons(&inputs), vec![AlterationReason::EqOrEffects]);
        }
    }

    #[kithara::test]
    fn nonfinite_controls_and_small_changes_are_not_bypass() {
        for speed in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut inputs = exclusive_pcm16();
            inputs.speed = speed;
            assert_eq!(verdict(&inputs), None, "{speed}");
            let snapshot = SignalPathSnapshot::from(&inputs);
            assert!(matches!(
                snapshot.stages[2],
                SignalPathStage::TimeStretch { bypassed: None, .. }
            ));
            inputs.device.mode = OutputMode::SharedMixer;
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared), "{speed}");
        }
        for trim in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut inputs = exclusive_pcm16();
            inputs.loudness_trim_db = Some(trim);
            assert_eq!(verdict(&inputs), None, "{trim}");
            let snapshot = SignalPathSnapshot::from(&inputs);
            assert!(matches!(
                snapshot.stages[1],
                SignalPathStage::LoudnessTrim { bypassed: None, .. }
            ));
            inputs.device.mode = OutputMode::SharedMixer;
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared), "{trim}");
        }
        for speed in [1.0 + f32::EPSILON, -0.0] {
            let mut inputs = exclusive_pcm16();
            inputs.speed = speed;
            assert_eq!(
                reasons(&inputs),
                vec![AlterationReason::TimeStretchOrKeylock]
            );
        }
        let mut inputs = exclusive_pcm16();
        inputs.loudness_trim_db = Some(f32::MIN_POSITIVE);
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::LoudnessNormalization]
        );
        inputs = exclusive_pcm16();
        inputs.loudness_trim_db = Some(-0.0);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        inputs = exclusive_pcm16();
        inputs.speed = f32::NAN;
        inputs.keylock = true;
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::TimeStretchOrKeylock]
        );
        inputs = exclusive_pcm16();
        inputs.speed = f32::NAN;
        inputs.stretch_active = true;
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::TimeStretchOrKeylock]
        );
    }

    #[kithara::test]
    fn cache_and_unknown_adapter_need_published_preservation() {
        let mut inputs = exclusive_pcm16();
        inputs.transport = TransportOrigin::Cached;
        assert_eq!(verdict(&inputs), None);
        inputs.evidence.transport.cache = Some(F32);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
        inputs.evidence.transport.conversion = Some(ConversionPreservation::PrecisionLoss);
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
        inputs = exclusive_pcm16();
        inputs.evidence.eq_fx.external_port = Some(F32);
        inputs.evidence.eq_fx.return_format = Some(F32);
        inputs.evidence.eq_fx.conversion = None;
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn verdict_is_a_pure_projection() {
        let inputs = exclusive_pcm16();
        let before = inputs.clone();
        let snapshot = SignalPathSnapshot::from(&inputs);
        assert_eq!(snapshot.verdict, Some(SignalPathVerdict::BitPerfect));
        assert_eq!(inputs, before);
    }

    #[kithara::test]
    fn matching_counts_do_not_prove_channel_identity() {
        let mut inputs = exclusive_pcm16();
        inputs.source_layout = Some(ChannelLayout::unspecified(2));
        inputs.device.layout = Some(ChannelLayout::unspecified(2));
        assert_eq!(verdict(&inputs), None);
        inputs = exclusive_pcm16();
        inputs.media.channels = Some(1);
        inputs.device.channels = Some(1);
        assert_eq!(verdict(&inputs), None);
        inputs.device.channels = Some(2);
        assert_eq!(reasons(&inputs), vec![AlterationReason::ChannelOrderChange]);
    }

    #[kithara::test]
    fn stale_exact_flag_cannot_hide_source_or_cache_loss() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(32);
        inputs.source_format = Some(I32);
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
        inputs = exclusive_pcm16();
        inputs.evidence.transport.cache = Some(PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 8,
        });
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
    }

    #[kithara::test]
    fn stale_resampler_geometry_cannot_prove_exclusive_bypass() {
        let mut inputs = exclusive_pcm16();
        inputs.decoder_resampler = Some(ResamplerStage {
            input_rate_hz: Some(44_100),
            output_rate_hz: Some(44_100),
            bypassed: Some(true),
        });
        assert_eq!(verdict(&inputs), None);
        let snapshot = SignalPathSnapshot::from(&inputs);
        assert!(matches!(
            &snapshot.stages[5],
            SignalPathStage::Resampling { bypassed: None, .. }
        ));
        inputs = exclusive_pcm16();
        inputs.playback_resampler = Some(ResamplerStage {
            input_rate_hz: None,
            output_rate_hz: None,
            bypassed: Some(true),
        });
        assert_eq!(verdict(&inputs), None);
        let snapshot = SignalPathSnapshot::from(&inputs);
        assert!(matches!(
            &snapshot.stages[5],
            SignalPathStage::Resampling { bypassed: None, .. }
        ));
    }

    #[kithara::test]
    fn unknown_format_capacity_withholds_exclusive_verdict() {
        const UNKNOWN: PcmRepresentation = PcmRepresentation {
            domain: SampleDomain::Float,
            bit_depth: 16,
        };
        let probes: [fn(&mut PathInputs); 6] = [
            |inputs| inputs.device.sample_format = Some(UNKNOWN),
            |inputs| inputs.source_format = Some(UNKNOWN),
            |inputs| inputs.evidence.eq_fx.graph = Some(UNKNOWN),
            |inputs| inputs.evidence.transport.cache = Some(UNKNOWN),
            |inputs| {
                inputs.evidence.eq_fx.external_port = Some(UNKNOWN);
                inputs.evidence.eq_fx.return_format = Some(F32);
            },
            |inputs| {
                inputs.evidence.eq_fx.external_port = Some(F32);
                inputs.evidence.eq_fx.return_format = Some(UNKNOWN);
            },
        ];
        for (position, probe) in probes.into_iter().enumerate() {
            let mut inputs = exclusive_pcm16();
            probe(&mut inputs);
            assert_eq!(verdict(&inputs), None, "unknown format {position}");
        }
    }

    #[kithara::test]
    fn external_adapter_requires_both_port_formats() {
        for (port, returned) in [(None, Some(F32)), (Some(F32), None)] {
            let mut inputs = exclusive_pcm16();
            inputs.evidence.eq_fx.external_port = port;
            inputs.evidence.eq_fx.return_format = returned;
            assert_eq!(verdict(&inputs), None, "{port:?} -> {returned:?}");
        }
        let mut inputs = exclusive_pcm16();
        inputs.evidence.eq_fx.external_port = Some(F32);
        inputs.evidence.eq_fx.return_format = Some(F32);
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
    }

    #[kithara::test]
    fn unknown_channel_order_does_not_prove_a_channel_change() {
        for (source, device) in [
            (ChannelLayout::unspecified(2), ChannelLayout::STEREO),
            (ChannelLayout::STEREO, ChannelLayout::unspecified(2)),
        ] {
            let mut inputs = exclusive_pcm16();
            inputs.source_layout = Some(source);
            inputs.device.layout = Some(device);
            assert_eq!(verdict(&inputs), None);
            inputs.device.mode = OutputMode::SharedMixer;
            assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));
        }
    }

    #[kithara::test]
    fn stage_bits_above_source_withhold_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.device.sample_format = Some(I24);
        inputs.evidence.transport.significant_bits = Some(24);
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn narrow_accumulator_withholds_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.transport.accumulator = Some(PcmRepresentation {
            domain: SampleDomain::SignedInt,
            bit_depth: 8,
        });
        assert!(reasons(&inputs).is_empty());
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn f32_source_format_cannot_carry_thirty_two_significant_bits() {
        let native = exact_evidence(I32, 32);
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(32);
        inputs.source_format = Some(F32);
        inputs.device.sample_format = Some(I32);
        inputs.evidence = PathEvidence {
            transport: native,
            loudness: native,
            stretch: native,
            eq_fx: native,
            dynamics: native,
            resampling: native,
            output: native,
        };
        let expected = vec![AlterationReason::PrecisionReduction {
            stage: PathStage::TransportAndCodec,
        }];
        assert_eq!(reasons(&inputs), expected);
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(reasons(&inputs), expected);
    }

    #[kithara::test]
    fn unknown_source_bits_name_the_owning_stage() {
        let claimed = StageEvidence {
            graph: Some(F32),
            significant_bits: Some(32),
            conversion: Some(ConversionPreservation::Exact),
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        };
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = None;
        inputs.source_format = Some(I32);
        inputs.device.sample_format = Some(I32);
        inputs.evidence = PathEvidence {
            transport: claimed,
            loudness: claimed,
            stretch: claimed,
            eq_fx: claimed,
            dynamics: claimed,
            resampling: claimed,
            output: claimed,
        };
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::PrecisionReduction {
                stage: PathStage::TransportAndCodec,
            }]
        );
    }

    #[kithara::test]
    fn shared_snapshot_marks_os_mixer_on_output_stage() {
        let inputs = shared_transparent();
        let snapshot = SignalPathSnapshot::from(&inputs);
        assert_eq!(snapshot.verdict, Some(SignalPathVerdict::Shared));
        match &snapshot.stages[6] {
            SignalPathStage::OutputDevice(device, _) => {
                assert_eq!(device.mode, OutputMode::SharedMixer);
                assert_eq!(device.sample_format, Some(I24));
                assert_eq!(device.sample_rate_hz, Some(48_000));
            }
            other => panic!("unexpected output stage: {other:?}"),
        }
    }

    #[kithara::test]
    fn zero_source_bits_rate_channels_and_speed_are_not_transparent() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(0);
        assert_eq!(verdict(&inputs), None);

        inputs = exclusive_pcm16();
        inputs.media.sample_rate = Some(0);
        assert_eq!(verdict(&inputs), None);
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));

        inputs = exclusive_pcm16();
        inputs.device.sample_rate_hz = Some(0);
        assert_eq!(verdict(&inputs), None);
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));

        inputs = exclusive_pcm16();
        inputs.media.channels = Some(0);
        assert_eq!(verdict(&inputs), None);
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));

        inputs = exclusive_pcm16();
        inputs.device.channels = Some(0);
        assert_eq!(verdict(&inputs), None);
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::Shared));

        inputs = exclusive_pcm16();
        inputs.speed = 0.0;
        assert_eq!(
            reasons(&inputs),
            vec![AlterationReason::TimeStretchOrKeylock]
        );
    }

    #[kithara::test]
    fn unknown_accumulator_capacity_withholds_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.evidence.transport.accumulator = Some(PcmRepresentation {
            domain: SampleDomain::Float,
            bit_depth: 16,
        });
        assert!(reasons(&inputs).is_empty());
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn exclusive_float_device_format_withholds_bit_perfect() {
        let mut inputs = exclusive_pcm16();
        inputs.device.sample_format = Some(F32);
        assert!(reasons(&inputs).is_empty());
        assert_eq!(verdict(&inputs), None);
    }

    #[kithara::test]
    fn layout_counts_prove_a_channel_change_without_explicit_counts() {
        let mut inputs = exclusive_pcm16();
        inputs.media.channels = None;
        inputs.device.channels = None;
        inputs.source_layout = Some(ChannelLayout::unspecified(1));
        inputs.device.layout = Some(ChannelLayout::unspecified(2));
        assert_eq!(reasons(&inputs), vec![AlterationReason::ChannelOrderChange]);
        assert_eq!(
            verdict(&inputs),
            Some(SignalPathVerdict::Altered(vec![
                AlterationReason::ChannelOrderChange
            ]))
        );
    }

    #[kithara::test]
    fn stereo_layouts_prove_channels_when_count_fields_are_absent() {
        let mut inputs = exclusive_pcm16();
        inputs.media.channels = None;
        inputs.device.channels = None;
        assert_eq!(verdict(&inputs), Some(SignalPathVerdict::BitPerfect));
    }

    #[kithara::test]
    fn zero_source_bits_do_not_mask_a_later_precision_loss() {
        let mut inputs = exclusive_pcm16();
        inputs.source_bit_depth = Some(0);
        inputs.source_format = Some(I32);
        let wide = StageEvidence {
            graph: Some(I32),
            significant_bits: Some(24),
            conversion: Some(ConversionPreservation::Exact),
            dither: Some(AppliedDither::None),
            ..StageEvidence::default()
        };
        inputs.evidence = PathEvidence {
            transport: wide,
            loudness: wide,
            stretch: wide,
            eq_fx: wide,
            dynamics: wide,
            resampling: wide,
            output: wide,
        };
        let expected = vec![AlterationReason::PrecisionReduction {
            stage: PathStage::OutputDevice,
        }];
        assert_eq!(reasons(&inputs), expected);
        assert!(matches!(
            verdict(&inputs),
            Some(SignalPathVerdict::Altered(_))
        ));
        inputs.device.mode = OutputMode::SharedMixer;
        assert_eq!(reasons(&inputs), expected);
        assert!(matches!(
            verdict(&inputs),
            Some(SignalPathVerdict::Altered(_))
        ));
    }
}
