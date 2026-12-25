use kithara::{
    play::{
        AlterationReason as AR, AppliedDither, ConversionPreservation, OutputMode, ResamplerStage,
        SignalPathSnapshot, SignalPathStage as Stage, SignalPathVerdict as Verdict, StageEvidence,
        TransportOrigin as TO,
    },
    signal::SampleDomain as SD,
    stream::{AudioCodec as AC, ContainerFormat as CF},
};

type RS = Option<ResamplerStage>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalStageRow {
    pub(crate) label: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
}

fn row(label: &'static str, detail: impl Into<String>, on: bool, off: bool) -> SignalStageRow {
    let status = match (on, off) {
        (true, _) => "ACTIVE",
        (false, true) => "BYPASSED",
        (false, false) => "UNVERIFIED",
    };
    SignalStageRow {
        label,
        status,
        detail: detail.into(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalPathView {
    pub(crate) verdict: &'static str,
    pub(crate) summary: String,
    pub(crate) stages: Vec<SignalStageRow>,
}

impl From<Option<&SignalPathSnapshot>> for SignalPathView {
    fn from(snapshot: Option<&SignalPathSnapshot>) -> Self {
        let Some(snap) = snapshot else {
            return Self::default();
        };
        let bp = ("BIT-PERFECT", "Exclusive lossless bit-perfect path".into());
        let (verdict, summary) = match snap.verdict.as_ref() {
            Some(Verdict::BitPerfect) => bp,
            Some(Verdict::Shared) => ("SHARED", "Transparent path via shared OS mixer".into()),
            Some(Verdict::Altered(r)) => {
                let list: Vec<&str> = r.iter().map(reason_label).collect();
                ("ALTERED", list.join(", "))
            }
            None => ("UNVERIFIED", "Unverified exclusive signal path".into()),
            Some(_) => ("UNVERIFIED", "Unverified signal path".into()),
        };
        Self {
            verdict,
            summary,
            stages: snap.stages.iter().map(stage_row).collect(),
        }
    }
}

fn reason_label(reason: &AR) -> &'static str {
    match reason {
        AR::LossyCodec => "Lossy codec",
        AR::PrecisionReduction { .. } => "Precision reduction",
        AR::LoudnessNormalization => "Loudness trim",
        AR::TimeStretchOrKeylock => "Time-stretch or keylock",
        AR::EqOrEffects => "EQ or FX",
        AR::LimiterOrCrossfade => "Limiter or crossfade",
        AR::SampleRateConversion => "Sample-rate conversion",
        AR::AppliedDither { .. } => "Applied dither",
        AR::ChannelOrderChange => "Channel order change",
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

fn join<const N: usize>(parts: [Option<String>; N]) -> String {
    let items: Vec<String> = parts.into_iter().flatten().collect();
    items.join(" / ")
}

fn stage_row(stage: &Stage) -> SignalStageRow {
    const EQ_TXT: [&str; 4] = ["Flat", "FX active", "EQ active", "EQ + FX"];
    const DYN_TXT: [&str; 4] = [
        "Active",
        "Crossfade active",
        "Limiter active",
        "Limiter + Crossfade",
    ];
    match stage {
        Stage::TransportAndCodec {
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
            let s = match origin {
                TO::Local => "Local",
                TO::RemoteProgressive => "Remote",
                TO::Hls { adaptive: true } => "HLS auto",
                TO::Hls { adaptive: false } => "HLS manual",
                TO::Cached => "Cached",
                _ => "Unknown",
            };
            let (p0, p1) = (Some(s.into()), variant_index.map(|i| format!("v{i}")));
            let (p2, p3) = (container.map(cf_str), codec.map(ac_str));
            let p4 = bitrate_kbps.map(|k| format!("{k} kbps"));
            let (p5, p6) = (sample_rate_hz.map(khz), channels.map(|n| format!("{n}ch")));
            let p7 = source_bit_depth.map(|n| format!("{n}-bit"));
            let txt = join([p0, p1, p2, p3, p4, p5, p6, p7]);
            row("Transport & Codec", txt, true, false)
        }
        Stage::LoudnessTrim {
            gain_db,
            bypassed,
            evidence,
        } => {
            let alt = altered(evidence);
            let (on, off) = (
                *bypassed == Some(false) || alt,
                *bypassed == Some(true) && !alt,
            );
            let txt = match (on, off) {
                (true, _) => gain_db.map_or_else(|| "Active".into(), |db| format!("{db:+.1} dB")),
                (false, true) => "0.0 dB".into(),
                (false, false) => "Unverified".into(),
            };
            row("Loudness Trim", txt, on, off)
        }
        Stage::TimeStretch {
            speed,
            keylock,
            backend,
            bypassed,
            evidence,
        } => {
            let on = *bypassed == Some(false) || altered(evidence);
            let a = Some(format!("{speed:.2}x"));
            let m = keylock.then(|| "Keylock on".into());
            let k = backend.filter(|_| on).map(|x| format!("{x:?}"));
            let off = !on && *bypassed == Some(true);
            row("Time-Stretch", join([a, m, k]), on, off)
        }
        Stage::EqAndFx {
            eq_active,
            fx_active,
            bypassed,
            evidence,
        } => {
            let on = !*bypassed || altered(evidence);
            let txt = EQ_TXT[(usize::from(*eq_active) << 1) | usize::from(*fx_active)];
            row("EQ & FX", txt, on, !on)
        }
        Stage::DynamicsAndMix {
            limiter_active,
            crossfade_active,
            bypassed,
            evidence: ev,
        } => {
            let on = !*bypassed || altered(ev);
            let ver = ev.conversion.is_some() || ev.graph.is_some() || ev.dither.is_some();
            let off = !on && *bypassed && ver;
            let idx = (usize::from(*limiter_active) << 1) | usize::from(*crossfade_active);
            let txt = match (on, off) {
                (true, _) => DYN_TXT[idx],
                (false, true) => "Bypassed",
                (false, false) => "Unverified",
            };
            row("Limiter & Crossfade", txt, on, off)
        }
        Stage::Resampling {
            decoder_resampler: d,
            playback_resampler: p,
            os_resampler_active: os,
            bypassed,
            evidence,
        } => resampling_row(*d, *p, *os == Some(true), *bypassed, altered(evidence)),
        Stage::OutputDevice(dev, ev) => {
            let ex = dev.mode == OutputMode::ExclusiveDirect;
            let mode = if ex { "Exclusive" } else { "Shared mixer" };
            let p = dev.sample_format.map(|f| {
                let ch = match f.domain {
                    SD::Float => 'f',
                    SD::SignedInt => 'i',
                    SD::UnsignedInt => 'u',
                };
                format!("{ch}{}", f.bit_depth)
            });
            let (n, h) = (dev.name.clone(), dev.sample_rate_hz.map(khz));
            let d = (ev.dither == Some(AppliedDither::Tpdf)).then(|| "TPDF".into());
            let txt = join([Some(mode.into()), n, h, p, d]);
            row("Output Device", txt, true, false)
        }
        _ => row("Stage", "Unverified", false, false),
    }
}

fn resampling_row(dec: RS, play: RS, os_on: bool, b: Option<bool>, alt: bool) -> SignalStageRow {
    let pairs = |s: ResamplerStage| s.input_rate_hz.zip(s.output_rate_hz);
    let span = |s: ResamplerStage| {
        let on = s.bypassed == Some(false) || pairs(s).is_some_and(|(x, y)| x != y);
        on.then(|| match (s.input_rate_hz, s.output_rate_hz) {
            (Some(src), Some(dst)) => format!("{} -> {}", khz(src), khz(dst)),
            (_, Some(r)) | (Some(r), None) => khz(r),
            _ => "Active".into(),
        })
    };
    let ok = |s: ResamplerStage| {
        s.bypassed == Some(true) && pairs(s).is_some_and(|(x, y)| x > 0 && x == y)
    };
    let a = dec.and_then(span);
    let p_span = play.and_then(span).filter(|p| a.as_ref() != Some(p));
    let on = b == Some(false) || alt || os_on || a.is_some() || p_span.is_some();
    let sw_off = dec.is_some_and(ok)
        && play.is_some_and(ok)
        && dec.and_then(|s| s.output_rate_hz) == play.and_then(|s| s.output_rate_hz);
    let off = !on && (b == Some(true) || sw_off);
    let txt = match (on, off) {
        (true, _) => {
            let s = join([a, p_span, os_on.then(|| "OS resampler".into())]);
            if s.is_empty() { "Active".into() } else { s }
        }
        (false, true) => {
            let hz = play
                .or(dec)
                .and_then(|s| s.output_rate_hz.or(s.input_rate_hz));
            let r = hz.map_or_else(|| "Bypassed".into(), khz);
            let suf = if b == Some(true) {
                ""
            } else {
                " / OS unverified"
            };
            format!("{r}{suf}")
        }
        (false, false) => "Unverified".into(),
    };
    row("Resampling", txt, on, off)
}

fn cf_str(c: CF) -> String {
    match c {
        CF::Fmp4 => "fMP4".into(),
        CF::MpegTs => "MPEG-TS".into(),
        CF::MpegAudio => "MP3".into(),
        _ => format!("{c:?}").to_ascii_uppercase(),
    }
}

fn ac_str(c: AC) -> String {
    match c {
        AC::AacLc | AC::AacHe | AC::AacHeV2 => "AAC".into(),
        AC::Vorbis | AC::Opus => format!("{c:?}"),
        _ => format!("{c:?}").to_ascii_uppercase(),
    }
}
