use kithara::{
    play::{
        AlterationReason as AR, AppliedDither::Tpdf, ConversionPreservation::PrecisionLoss as Loss,
        DeviceStage, OutputMode as OM, ResamplerStage, SignalPathSnapshot,
        SignalPathStage as Stage, SignalPathVerdict as Verdict, StageEvidence,
        TransportOrigin as TO,
    },
    signal::SampleDomain as SD,
    stream::{AudioCodec as AC, ContainerFormat as CF},
};

type RS = Option<ResamplerStage>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum StageStatus {
    Active,
    Bypassed,
    #[default]
    Unverified,
}

impl StageStatus {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Bypassed => "BYPASSED",
            Self::Unverified => "UNVERIFIED",
        }
    }

    pub(crate) const fn text_key(self) -> &'static str {
        match self {
            Self::Active => "deck.signal_path.status.active",
            Self::Bypassed => "deck.signal_path.status.bypassed",
            Self::Unverified => "deck.signal_path.status.unverified",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum VerdictKind {
    #[default]
    None,
    BitPerfect,
    Shared,
    Altered,
    Unverified,
}

impl VerdictKind {
    pub(crate) const fn is_clean(self) -> bool {
        matches!(self, Self::BitPerfect | Self::Shared)
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::BitPerfect => "BIT-PERFECT",
            Self::Shared => "SHARED",
            Self::Altered => "ALTERED",
            Self::Unverified => "UNVERIFIED",
        }
    }

    pub(crate) const fn text_key(self) -> &'static str {
        match self {
            Self::None => "",
            Self::BitPerfect => "deck.signal_path.verdict.bit_perfect",
            Self::Shared => "deck.signal_path.verdict.shared",
            Self::Altered => "deck.signal_path.verdict.altered",
            Self::Unverified => "deck.signal_path.verdict.unverified",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalStageRow {
    pub(crate) status: StageStatus,
    pub(crate) detail: String,
}

fn row(detail: impl Into<String>, on: bool, off: bool) -> SignalStageRow {
    let status = if on {
        StageStatus::Active
    } else if off {
        StageStatus::Bypassed
    } else {
        StageStatus::Unverified
    };
    SignalStageRow {
        status,
        detail: detail.into(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalPathView {
    pub(crate) summary: String,
    pub(crate) stages: Vec<SignalStageRow>,
    pub(crate) verdict: VerdictKind,
}

impl From<Option<&SignalPathSnapshot>> for SignalPathView {
    fn from(snapshot: Option<&SignalPathSnapshot>) -> Self {
        let Some(snap) = snapshot else {
            return Self::default();
        };
        let (verdict, summary) = match snap.verdict.as_ref() {
            Some(Verdict::BitPerfect) => (
                VerdictKind::BitPerfect,
                "Exclusive lossless bit-perfect path".into(),
            ),
            Some(Verdict::Shared) => (
                VerdictKind::Shared,
                "Transparent path via shared OS mixer".into(),
            ),
            Some(Verdict::Altered(r)) => {
                let list: Vec<&str> = r.iter().copied().map(reason_label).collect();
                (VerdictKind::Altered, list.join(", "))
            }
            None => (
                VerdictKind::Unverified,
                "Unverified exclusive signal path".into(),
            ),
            Some(_) => (VerdictKind::Unverified, "Unverified signal path".into()),
        };
        let (mut source_rate, mut device_rate) = (None, None);
        for stage in &snap.stages {
            match stage {
                Stage::TransportAndCodec { sample_rate_hz, .. } => {
                    source_rate = *sample_rate_hz;
                }
                Stage::OutputDevice(dev, _) => device_rate = dev.sample_rate_hz,
                _ => {}
            }
        }
        Self {
            summary,
            stages: snap
                .stages
                .iter()
                .map(|stage| stage_row(stage, source_rate, device_rate))
                .collect(),
            verdict,
        }
    }
}

const fn reason_label(reason: AR) -> &'static str {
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

fn stage_row(stage: &Stage, source_rate: Option<u32>, device_rate: Option<u32>) -> SignalStageRow {
    const EQ_TXT: [&str; 4] = ["Flat", "FX active", "EQ active", "EQ + FX"];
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
            let s = transport_origin_label(origin);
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
        } => loudness_row(*g, *b, ev),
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
        } => dynamics_row((*lim, *xf), *b, ev),
        Stage::Resampling {
            decoder_resampler: d,
            playback_resampler: p,
            os_resampler_active: os,
            bypassed: b,
            ..
        } => resampling_row((*d, *p), *os, *b, (source_rate, device_rate)),
        Stage::OutputDevice(dev, ev) => output_row(dev, ev),
        _ => row("Unverified", false, false),
    }
}

const fn transport_origin_label(origin: &TO) -> &'static str {
    match origin {
        TO::Local => "Local",
        TO::RemoteProgressive => "Remote",
        TO::Hls { adaptive: true } => "HLS auto",
        TO::Hls { adaptive: false } => "HLS manual",
        TO::Cached => "Cached",
        _ => "Unknown",
    }
}

fn loudness_row(
    gain_db: Option<f32>,
    bypassed: Option<bool>,
    ev: &StageEvidence,
) -> SignalStageRow {
    let alt = altered(ev);
    let (on, off) = (
        bypassed == Some(false) || alt,
        bypassed == Some(true) && !alt,
    );
    let default_txt = if off { "0.0 dB" } else { "Unverified" };
    let txt = on.then(|| gain_db.map_or_else(|| "Active".into(), |db| format!("{db:+.1} dB")));
    row(txt.unwrap_or_else(|| default_txt.into()), on, off)
}

fn dynamics_row((lim, xf): (bool, bool), bypassed: bool, ev: &StageEvidence) -> SignalStageRow {
    const DYN_TXT: [&str; 4] = [
        "Active",
        "Crossfade active",
        "Limiter active",
        "Limiter + Crossfade",
    ];
    let on = !bypassed || altered(ev);
    let ver = ev.conversion.is_some() || ev.graph.is_some() || ev.dither.is_some();
    let off = !on && bypassed && ver;
    let idx = (usize::from(lim) << 1) | usize::from(xf);
    let act = DYN_TXT[idx];
    let txt = if on {
        act
    } else if off {
        "Bypassed"
    } else {
        "Unverified"
    };
    row(txt, on, off)
}

fn output_row(dev: &DeviceStage, ev: &StageEvidence) -> SignalStageRow {
    let mode = if dev.mode == OM::ExclusiveDirect {
        "Exclusive"
    } else {
        "Shared mixer"
    };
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

fn resampling_row(
    (dec, play): (RS, RS),
    os: Option<bool>,
    bypassed: Option<bool>,
    (source_rate, device_rate): (Option<u32>, Option<u32>),
) -> SignalStageRow {
    let span = |s: ResamplerStage| {
        let (x, y) = (s.input_rate_hz, s.output_rate_hz);
        (s.bypassed == Some(false) || x.zip(y).is_some_and(|(i, o)| i != o)).then(|| match (x, y) {
            (Some(src), Some(dst)) => format!("{} -> {}", khz(src), khz(dst)),
            (_, Some(r)) | (Some(r), None) => khz(r),
            _ => "Active".into(),
        })
    };
    let bypass_rate = |s: ResamplerStage| {
        s.output_rate_hz
            .filter(|&hz| hz > 0 && s.bypassed == Some(true) && s.input_rate_hz == Some(hz))
    };
    let detail = match bypassed {
        Some(false) => {
            let decoder = dec.and_then(span);
            let playback = play.and_then(span).filter(|p| decoder.as_ref() != Some(p));
            let system = (os == Some(true)).then(|| "OS resampler".into());
            let rates = join([decoder, playback, system]);
            if rates.is_empty() {
                "Active".into()
            } else {
                rates
            }
        }
        Some(true) => play
            .and_then(|s| s.output_rate_hz)
            .map_or_else(|| "Bypassed".into(), khz),
        None => match (dec.and_then(bypass_rate), play.and_then(bypass_rate)) {
            (Some(d), Some(p))
                if d == p && os.is_none() && source_rate == Some(p) && device_rate == Some(p) =>
            {
                format!("{} / OS unverified", khz(p))
            }
            _ => "Unverified".into(),
        },
    };
    row(detail, bypassed == Some(false), bypassed == Some(true))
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
