use kithara::{
    play::{
        AlterationReason, AppliedDither, ConversionPreservation, OutputMode, PcmRepresentation,
        ResamplerStage, SignalPathSnapshot, SignalPathStage, SignalPathVerdict, StageEvidence,
        StretchBackendKind, TransportOrigin,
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
        let status = match (active, bypassed) {
            (true, _) => "ACTIVE",
            (_, true) => "BYPASSED",
            _ => "UNVERIFIED",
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
    const SCALE: f64 = 1_000.0;
    format!("{:.1} kHz", f64::from(hz) / SCALE)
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
            let src = match origin {
                TransportOrigin::Local => "Local",
                TransportOrigin::RemoteProgressive => "Remote",
                TransportOrigin::Hls { adaptive: true } => "HLS auto",
                TransportOrigin::Hls { adaptive: false } => "HLS manual",
                TransportOrigin::Cached => "Cached",
                _ => "Unknown",
            };
            let detail = join_parts([
                Some(src.into()),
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
            let off = !active && *bypassed == Some(true);
            let detail = match (active, off) {
                (true, _) => gain_db.map_or_else(|| "Active".into(), |db| format!("{db:+.1} dB")),
                (false, true) => "0.0 dB".into(),
                _ => "Unverified".into(),
            };
            SignalStageRow::new("Loudness Trim", detail, active, off)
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
                StretchBackendKind::Unknown => "Unknown".into(),
            });
            let detail = join_parts([
                Some(format!("{speed:.2}x")),
                keylock.then(|| "Keylock on".into()),
                kind,
            ]);
            SignalStageRow::new(
                "Time-Stretch",
                detail,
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
            let txt = match (*eq_active, *fx_active) {
                (true, true) => "EQ + FX",
                (true, false) => "EQ active",
                (false, true) => "FX active",
                (false, false) => "Flat",
            };
            SignalStageRow::new("EQ & FX", txt.into(), active, !active)
        }
        SignalPathStage::DynamicsAndMix {
            limiter_active,
            crossfade_active,
            bypassed,
            evidence,
        } => {
            let active = !*bypassed || altered(evidence);
            let verified = evidence.conversion.is_some()
                || evidence.graph.is_some()
                || evidence.dither.is_some();
            let off = !active && *bypassed && verified;
            let txt = match (active, *limiter_active, *crossfade_active, off) {
                (true, true, true, _) => "Limiter + Crossfade",
                (true, true, false, _) => "Limiter active",
                (true, false, true, _) => "Crossfade active",
                (true, false, false, _) => "Active",
                (false, _, _, true) => "Bypassed",
                _ => "Unverified",
            };
            SignalStageRow::new("Limiter & Crossfade", txt.into(), active, off)
        }
        SignalPathStage::Resampling {
            decoder_resampler,
            playback_resampler,
            os_resampler_active,
            bypassed,
            evidence,
        } => resampling_row(
            (*decoder_resampler, *playback_resampler),
            *os_resampler_active,
            *bypassed,
            altered(evidence),
        ),
        SignalPathStage::OutputDevice(device, evidence) => {
            let mode = if device.mode == OutputMode::ExclusiveDirect {
                "Exclusive"
            } else {
                "Shared mixer"
            };
            let detail = join_parts([
                Some(mode.into()),
                device.name.clone(),
                device.sample_rate_hz.map(khz),
                device.sample_format.map(format_label),
                (evidence.dither == Some(AppliedDither::Tpdf)).then(|| "TPDF".into()),
            ]);
            SignalStageRow::new("Output Device", detail, true, false)
        }
        _ => SignalStageRow::new("Stage", "Unverified".into(), false, false),
    }
}

fn active_span(stage: Option<ResamplerStage>) -> Option<String> {
    let s = stage?;
    let converts = s.bypassed == Some(false)
        || matches!((s.input_rate_hz, s.output_rate_hz), (Some(a), Some(b)) if a != b);
    converts.then(|| match (s.input_rate_hz, s.output_rate_hz) {
        (Some(src), Some(dst)) => format!("{} -> {}", khz(src), khz(dst)),
        (_, Some(r)) | (Some(r), None) => khz(r),
        _ => "Active".into(),
    })
}

fn stage_bypassed(stage: Option<ResamplerStage>) -> bool {
    stage.is_some_and(|s| {
        s.bypassed == Some(true)
            && matches!((s.input_rate_hz, s.output_rate_hz), (Some(a), Some(b)) if a > 0 && a == b)
    })
}

fn resampling_row(
    sw: (Option<ResamplerStage>, Option<ResamplerStage>),
    os_active: Option<bool>,
    bypassed: Option<bool>,
    ev_altered: bool,
) -> SignalStageRow {
    let (dec, play) = sw;
    let d_span = active_span(dec);
    let p_span = active_span(play).filter(|p| d_span.as_ref() != Some(p));
    let os_on = os_active == Some(true);
    let active =
        bypassed == Some(false) || ev_altered || os_on || d_span.is_some() || p_span.is_some();
    let sw_off = stage_bypassed(dec)
        && stage_bypassed(play)
        && dec.and_then(|s| s.output_rate_hz) == play.and_then(|s| s.output_rate_hz);
    let off = !active && (bypassed == Some(true) || sw_off);
    let detail = if active {
        let s = join_parts([d_span, p_span, os_on.then(|| "OS resampler".into())]);
        if s.is_empty() { "Active".into() } else { s }
    } else if off {
        let r = play
            .or(dec)
            .and_then(|s| s.output_rate_hz.or(s.input_rate_hz))
            .map_or_else(|| "Bypassed".into(), khz);
        if bypassed == Some(true) {
            r
        } else {
            format!("{r} / OS unverified")
        }
    } else {
        "Unverified".into()
    };
    SignalStageRow::new("Resampling", detail, active, off)
}

fn format_label(fmt: PcmRepresentation) -> String {
    match (fmt.domain, fmt.bit_depth) {
        (SampleDomain::Float, bits) => format!("f{bits}"),
        (SampleDomain::SignedInt, bits) => format!("i{bits}"),
        (SampleDomain::UnsignedInt, bits) => format!("u{bits}"),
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
