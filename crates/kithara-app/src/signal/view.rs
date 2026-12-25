use kithara::{
    play::{
        AlterationReason, AppliedDither, ConversionPreservation, DeviceStage, OutputMode,
        PcmRepresentation, ResamplerStage, SignalPathSnapshot, SignalPathStage, SignalPathVerdict,
        StageEvidence, StretchBackendKind, TransportOrigin,
    },
    signal::SampleDomain,
    stream::{AudioCodec, ContainerFormat},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalStageRow {
    pub(crate) label: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
    pub(crate) active: bool,
    pub(crate) bypassed: bool,
}

impl SignalStageRow {
    fn new(label: &'static str, detail: String, active: bool, bypassed: bool) -> Self {
        let status = if active {
            "ACTIVE"
        } else if bypassed {
            "BYPASSED"
        } else {
            "UNVERIFIED"
        };
        Self {
            label,
            status,
            detail,
            active,
            bypassed,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalPathView {
    pub(crate) verdict: &'static str,
    pub(crate) summary: String,
    pub(crate) stages: Vec<SignalStageRow>,
    pub(crate) clean: bool,
    pub(crate) unverified: bool,
}

impl From<Option<&SignalPathSnapshot>> for SignalPathView {
    fn from(snapshot: Option<&SignalPathSnapshot>) -> Self {
        let Some(snap) = snapshot else {
            return Self::default();
        };
        let (verdict, summary) = match snap.verdict.as_ref() {
            Some(SignalPathVerdict::BitPerfect) => {
                ("BIT-PERFECT", "Exclusive lossless bit-perfect path".into())
            }
            Some(SignalPathVerdict::Shared) => {
                ("SHARED", "Transparent path via shared OS mixer".into())
            }
            Some(SignalPathVerdict::Altered(reasons)) => {
                let items: Vec<&str> = reasons.iter().map(reason_label).collect();
                ("ALTERED", items.join(", "))
            }
            None => ("UNVERIFIED", "Unverified exclusive signal path".into()),
            Some(_) => ("UNVERIFIED", "Unverified signal path".into()),
        };
        Self {
            verdict,
            summary,
            stages: snap.stages.iter().map(stage_row).collect(),
            clean: matches!(verdict, "BIT-PERFECT" | "SHARED"),
            unverified: verdict == "UNVERIFIED",
        }
    }
}

fn reason_label(reason: &AlterationReason) -> &'static str {
    match reason {
        AlterationReason::LossyCodec => "Lossy codec",
        AlterationReason::PrecisionReduction { .. } => "Precision reduction",
        AlterationReason::LoudnessNormalization => "Loudness trim",
        AlterationReason::TimeStretchOrKeylock => "Time-stretch or keylock",
        AlterationReason::EqOrEffects => "EQ or FX",
        AlterationReason::LimiterOrCrossfade => "Limiter or crossfade",
        AlterationReason::SampleRateConversion => "Sample-rate conversion",
        AlterationReason::AppliedDither { .. } => "Applied dither",
        AlterationReason::ChannelOrderChange => "Channel order change",
        _ => "Altered",
    }
}

fn altered(ev: &StageEvidence) -> bool {
    ev.dither == Some(AppliedDither::Tpdf)
        || ev.conversion == Some(ConversionPreservation::PrecisionLoss)
}

fn khz(hz: u32) -> String {
    const HZ_PER_KHZ: u32 = 1_000;
    const KHZ_TENTHS: u32 = 100;
    format!("{}.{} kHz", hz / HZ_PER_KHZ, (hz % HZ_PER_KHZ) / KHZ_TENTHS)
}

fn join_parts<const N: usize>(parts: [Option<String>; N]) -> String {
    let items: Vec<String> = parts.into_iter().flatten().collect();
    items.join(" / ")
}

fn stage_row(stage: &SignalPathStage) -> SignalStageRow {
    match stage {
        SignalPathStage::TransportAndCodec {
            origin,
            variant_index,
            container,
            codec,
            sample_rate_hz,
            channels,
            bitrate_kbps,
            source_bit_depth,
            ..
        } => {
            let org = match origin {
                TransportOrigin::Local => "Local",
                TransportOrigin::RemoteProgressive => "Remote",
                TransportOrigin::Hls { adaptive: true } => "HLS auto",
                TransportOrigin::Hls { adaptive: false } => "HLS manual",
                TransportOrigin::Cached => "Cached",
                _ => "Unknown",
            };
            let detail = join_parts([
                Some(org.into()),
                variant_index.map(|idx| format!("v{idx}")),
                container.map(|c| container_name(c).into()),
                codec.map(|c| codec_name(c).into()),
                bitrate_kbps.map(|kbps| format!("{kbps} kbps")),
                sample_rate_hz.map(khz),
                channels.map(|ch| format!("{ch}ch")),
                source_bit_depth.map(|bits| format!("{bits}-bit")),
            ]);
            SignalStageRow::new("Transport & Codec", detail, true, false)
        }
        SignalPathStage::LoudnessTrim {
            gain_db,
            bypassed,
            evidence,
        } => {
            let active = *bypassed == Some(false) || altered(evidence);
            let detail = if active {
                gain_db.map_or_else(|| "Active".into(), |db| format!("{db:+.1} dB"))
            } else if *bypassed == Some(true) {
                "0.0 dB".into()
            } else {
                "Off".into()
            };
            SignalStageRow::new("Loudness Trim", detail, active, !active)
        }
        SignalPathStage::TimeStretch {
            speed,
            keylock,
            backend,
            bypassed,
            evidence,
        } => {
            let active = *bypassed == Some(false) || altered(evidence);
            let kind = backend.filter(|_| active).map(|b| match b {
                StretchBackendKind::Signalsmith => "Signalsmith".into(),
                StretchBackendKind::Bungee => "Bungee".into(),
                _ => "Unknown".into(),
            });
            let parts = [
                Some(format!("{speed:.2}x")),
                keylock.then(|| "Keylock on".into()),
                kind,
            ];
            SignalStageRow::new(
                "Time-Stretch",
                join_parts(parts),
                active,
                !active && *bypassed == Some(true),
            )
        }
        SignalPathStage::EqAndFx {
            eq_active,
            fx_active,
            bypassed,
            evidence,
        } => {
            let active = !*bypassed || altered(evidence);
            let txt = pair(
                (*eq_active, *fx_active),
                ("EQ + FX", "EQ active", "FX active", "Flat"),
            );
            SignalStageRow::new("EQ & FX", txt.into(), active, !active)
        }
        SignalPathStage::DynamicsAndMix {
            limiter_active,
            crossfade_active,
            bypassed,
            evidence,
        } => {
            let active = !*bypassed || altered(evidence);
            let labels = (
                "Limiter + Crossfade",
                "Limiter active",
                "Crossfade active",
                "Bypassed",
            );
            let txt = pair((*limiter_active, *crossfade_active), labels);
            SignalStageRow::new("Limiter & Crossfade", txt.into(), active, !active)
        }
        SignalPathStage::Resampling {
            decoder_resampler,
            playback_resampler,
            os_resampler_active,
            bypassed,
            evidence,
        } => {
            let active = *bypassed == Some(false) || altered(evidence);
            let off = !active && *bypassed == Some(true);
            let chosen = (*playback_resampler).or(*decoder_resampler);
            SignalStageRow::new(
                "Resampling",
                resample_detail(chosen, *os_resampler_active, (active, off)),
                active,
                off,
            )
        }
        SignalPathStage::OutputDevice(device, evidence) => output_row(device, evidence),
        _ => SignalStageRow::new("Stage", "Unverified".into(), false, false),
    }
}

const fn pair(
    flags: (bool, bool),
    labels: (&'static str, &'static str, &'static str, &'static str),
) -> &'static str {
    match flags {
        (true, true) => labels.0,
        (true, false) => labels.1,
        (false, true) => labels.2,
        (false, false) => labels.3,
    }
}

fn resample_detail(
    chosen: Option<ResamplerStage>,
    os_active: Option<bool>,
    state: (bool, bool),
) -> String {
    if os_active == Some(true) {
        return "OS resampler".into();
    }
    let (in_hz, out_hz) = (
        chosen.and_then(|s| s.input_rate_hz),
        chosen.and_then(|s| s.output_rate_hz),
    );
    match state {
        (true, _) => match (in_hz, out_hz) {
            (Some(src), Some(dst)) => format!("{} -> {}", khz(src), khz(dst)),
            (_, Some(r)) | (Some(r), None) => khz(r),
            _ => "Active".into(),
        },
        (false, true) => out_hz.or(in_hz).map_or_else(|| "Bypassed".into(), khz),
        (false, false) => "Unverified".into(),
    }
}

fn output_row(device: &DeviceStage, evidence: &StageEvidence) -> SignalStageRow {
    let mode = if device.mode == OutputMode::ExclusiveDirect {
        "Exclusive"
    } else {
        "Shared mixer"
    };
    let dither = (evidence.dither == Some(AppliedDither::Tpdf)).then(|| "TPDF".into());
    let detail = join_parts([
        Some(mode.into()),
        device.name.clone(),
        device.sample_rate_hz.map(khz),
        device.sample_format.map(format_label),
        dither,
    ]);
    SignalStageRow::new("Output Device", detail, true, false)
}

fn format_label(fmt: PcmRepresentation) -> String {
    const F32_BITS: u16 = 32;
    const F64_BITS: u16 = 64;
    match (fmt.domain, fmt.bit_depth) {
        (SampleDomain::Float, F32_BITS) => "f32".into(),
        (SampleDomain::Float, F64_BITS) => "f64".into(),
        (SampleDomain::SignedInt, bits) => format!("i{bits}"),
        (SampleDomain::UnsignedInt, bits) => format!("u{bits}"),
        (_, bits) => format!("{bits}-bit"),
    }
}

const fn container_name(c: ContainerFormat) -> &'static str {
    match c {
        ContainerFormat::Mp4 => "MP4",
        ContainerFormat::Fmp4 => "fMP4",
        ContainerFormat::MpegTs => "MPEG-TS",
        ContainerFormat::MpegAudio => "MP3",
        ContainerFormat::Adts => "ADTS",
        ContainerFormat::Flac => "FLAC",
        ContainerFormat::Wav => "WAV",
        ContainerFormat::Aiff => "AIFF",
        ContainerFormat::Ape => "APE",
        ContainerFormat::Ogg => "OGG",
        ContainerFormat::Caf => "CAF",
        ContainerFormat::Mkv => "MKV",
    }
}

const fn codec_name(c: AudioCodec) -> &'static str {
    match c {
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => "AAC",
        AudioCodec::Mp3 => "MP3",
        AudioCodec::Flac => "FLAC",
        AudioCodec::Vorbis => "Vorbis",
        AudioCodec::Opus => "Opus",
        AudioCodec::Alac => "ALAC",
        AudioCodec::Pcm => "PCM",
        AudioCodec::Adpcm => "ADPCM",
        AudioCodec::Ape => "APE",
    }
}
