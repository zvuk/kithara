use kithara::{
    play::{
        AlterationReason as AR, AppliedDither::Tpdf, ConversionPreservation::PrecisionLoss as Loss,
        OutputMode, ResamplerStage, SignalPathSnapshot, SignalPathStage as Stage,
        SignalPathVerdict as Verdict, StageEvidence, TransportOrigin as TO,
    },
    signal::SampleDomain as SD,
    stream::{AudioCodec as AC, ContainerFormat as CF},
};

type RS = Option<ResamplerStage>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalStageRow {
    pub(crate) status: &'static str,
    pub(crate) detail: String,
}

fn row(detail: impl Into<String>, on: bool, off: bool) -> SignalStageRow {
    let status = ["UNVERIFIED", "BYPASSED", "ACTIVE"][usize::from(on) + usize::from(on || off)];
    SignalStageRow {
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
        let mut out = Self::default();
        let bp = ("BIT-PERFECT", "Exclusive lossless bit-perfect path".into());
        (out.verdict, out.summary) = match snap.verdict.as_ref() {
            Some(Verdict::BitPerfect) => bp,
            Some(Verdict::Shared) => ("SHARED", "Transparent path via shared OS mixer".into()),
            Some(Verdict::Altered(r)) => {
                let list: Vec<&str> = r.iter().map(reason_label).collect();
                ("ALTERED", list.join(", "))
            }
            None => ("UNVERIFIED", "Unverified exclusive signal path".into()),
            Some(_) => ("UNVERIFIED", "Unverified signal path".into()),
        };
        out.stages = snap.stages.iter().map(stage_row).collect();
        out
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
    ev.dither == Some(Tpdf) || ev.conversion == Some(Loss)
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
    const DYN_TXT: &str = "Active|Crossfade active|Limiter active|Limiter + Crossfade";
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
            row(join([p0, p1, p2, p3, p4, p5, p6, p7]), true, false)
        }
        Stage::LoudnessTrim {
            gain_db: g,
            bypassed: b,
            evidence: ev,
        } => {
            let alt = altered(ev);
            let (on, off) = (*b == Some(false) || alt, *b == Some(true) && !alt);
            let fb = ["Unverified", "0.0 dB"][usize::from(off)];
            let txt = on.then(|| g.map_or_else(|| "Active".into(), |db| format!("{db:+.1} dB")));
            row(txt.unwrap_or_else(|| fb.into()), on, off)
        }
        Stage::TimeStretch {
            speed,
            keylock,
            backend,
            bypassed: b,
            evidence: ev,
        } => {
            let on = *b == Some(false) || altered(ev);
            let a = Some(format!("{speed:.2}x"));
            let m = keylock.then(|| "Keylock on".into());
            let k = backend.filter(|_| on).map(|x| format!("{x:?}"));
            row(join([a, m, k]), on, !on && *b == Some(true))
        }
        Stage::EqAndFx {
            eq_active: eq,
            fx_active: fx,
            bypassed: b,
            evidence: ev,
        } => {
            let on = !*b || altered(ev);
            row(EQ_TXT[(usize::from(*eq) << 1) | usize::from(*fx)], on, !on)
        }
        Stage::DynamicsAndMix {
            limiter_active: lim,
            crossfade_active: xf,
            bypassed: b,
            evidence: ev,
        } => {
            let on = !*b || altered(ev);
            let ver = ev.conversion.is_some() || ev.graph.is_some() || ev.dither.is_some();
            let off = !on && *b && ver;
            let idx = (usize::from(*lim) << 1) | usize::from(*xf);
            let act = DYN_TXT.split('|').nth(idx).unwrap_or("Active");
            let txt = [["Unverified", "Bypassed"][usize::from(off)], act][usize::from(on)];
            row(txt, on, off)
        }
        Stage::Resampling {
            decoder_resampler: d,
            playback_resampler: p,
            os_resampler_active: os,
            bypassed: b,
            evidence: ev,
        } => resampling_row(*d, *p, *os == Some(true), *b, altered(ev)),
        Stage::OutputDevice(dev, ev) => {
            let mode =
                ["Shared mixer", "Exclusive"][usize::from(dev.mode == OutputMode::ExclusiveDirect)];
            let p = dev.sample_format.map(|f| {
                let ch = match f.domain {
                    SD::Float => 'f',
                    SD::SignedInt => 'i',
                    SD::UnsignedInt => 'u',
                };
                format!("{ch}{}", f.bit_depth)
            });
            let (n, h) = (dev.name.clone(), dev.sample_rate_hz.map(khz));
            let d = (ev.dither == Some(Tpdf)).then(|| "TPDF".into());
            row(join([Some(mode.into()), n, h, p, d]), true, false)
        }
        _ => row("Unverified", false, false),
    }
}

fn resampling_row(dec: RS, play: RS, os_on: bool, b: Option<bool>, alt: bool) -> SignalStageRow {
    let span = |s: ResamplerStage| {
        let (x, y) = (s.input_rate_hz, s.output_rate_hz);
        (s.bypassed == Some(false) || x.zip(y).is_some_and(|(i, o)| i != o)).then(|| match (x, y) {
            (Some(src), Some(dst)) => format!("{} -> {}", khz(src), khz(dst)),
            (_, Some(r)) | (Some(r), None) => khz(r),
            _ => "Active".into(),
        })
    };
    let ok = |s: ResamplerStage| {
        (s.bypassed, s.input_rate_hz) == (Some(true), s.output_rate_hz)
            && s.output_rate_hz > Some(0)
    };
    let a = dec.and_then(span);
    let p_span = play.and_then(span).filter(|p| a.as_ref() != Some(p));
    let on = b == Some(false) || alt || os_on || a.is_some() || p_span.is_some();
    let sw_off = dec
        .zip(play)
        .is_some_and(|(d, p)| ok(d) && ok(p) && d.output_rate_hz == p.output_rate_hz);
    let off = !on && (b == Some(true) || sw_off);
    let s = join([a, p_span, os_on.then(|| "OS resampler".into())]);
    let act = if s.is_empty() { "Active".into() } else { s };
    let hz = play
        .or(dec)
        .and_then(|s| s.output_rate_hz.or(s.input_rate_hz));
    let r = hz.map_or_else(|| "Bypassed".into(), khz);
    let byp = format!(
        "{r}{}",
        [" / OS unverified", ""][usize::from(b == Some(true))]
    );
    let fb = ["Unverified".into(), byp];
    row(
        [fb[usize::from(off)].as_str(), &act][usize::from(on)],
        on,
        off,
    )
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
