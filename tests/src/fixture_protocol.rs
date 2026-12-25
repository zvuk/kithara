use std::num::NonZeroU32;

use kithara::stream::AudioCodec;
pub use kithara_test_fixtures::fmp4::GaplessEncoding;
use kithara_test_fixtures::signal::Wave;
use serde::{Deserialize, Serialize};

macro_rules! serde_wire_enum {
    ($module:ident, $ty:ident, $description:literal, { $($variant:ident => $wire:literal),+ $(,)? }) => {
        mod $module {
            use serde::{Deserialize, Deserializer, Serializer, de::Error as DeError};

            type Value = super::$ty;

            pub(super) fn serialize<S>(value: &Value, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                let wire = match value {
                    $(Value::$variant => $wire),+
                };
                serializer.serialize_str(wire)
            }

            pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                let wire = String::deserialize(deserializer)?;
                match wire.as_str() {
                    $($wire => Ok(Value::$variant),)+
                    _ => Err(DeError::custom(format!(
                        "unknown {} string: {wire}",
                        $description
                    ))),
                }
            }
        }
    };
}

serde_wire_enum!(serde_audio_codec, AudioCodec, "audio codec", {
    AacLc => "aac_lc",
    AacHe => "aac_he",
    AacHeV2 => "aac_he_v2",
    Mp3 => "mp3",
    Flac => "flac",
    Vorbis => "vorbis",
    Opus => "opus",
    Alac => "alac",
    Pcm => "pcm",
    Adpcm => "adpcm",
    Ape => "ape",
});

serde_wire_enum!(
    serde_gapless_encoding,
    GaplessEncoding,
    "gapless encoding",
    {
        None => "none",
        Edts => "edts",
        ItunSmpb => "itun_smpb",
        Both => "both",
    }
);

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum DataMode {
    TestPattern,
    SawWav {
        sample_rate: u32,
        channels: u16,
    },
    /// Per-variant PCM data; init segment carries the WAV header.
    PerVariantPcm {
        sample_rate: u32,
        channels: u16,
        patterns: Vec<PcmPattern>,
    },
    CustomData(Vec<u8>),
    CustomDataPerVariant(Vec<Vec<u8>>),
    BlobRef(String),
    BlobRefs(Vec<String>),
    /// Legacy ABR binary payload; prefer `PackagedAudioRequest`.
    AbrBinary,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub enum PcmPattern {
    Ascending,
    Descending,
    ShiftedAscending,
}

impl From<PcmPattern> for Wave {
    fn from(pattern: PcmPattern) -> Self {
        match pattern {
            PcmPattern::Ascending => Self::Sawtooth,
            PcmPattern::Descending => Self::SawtoothDescending,
            PcmPattern::ShiftedAscending => Self::SawtoothShifted,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum InitMode {
    None,
    /// Legacy fixed init `V{variant}-INIT:TEST_INIT_DATA`.
    TestInit,
    WavHeader {
        sample_rate: u32,
        channels: u16,
    },
    /// Missing entries produce an empty init segment.
    Custom(Vec<Vec<u8>>),
    BlobRefs(Vec<String>),
}

#[derive(Serialize, Deserialize, Clone, Debug, derive_more::From)]
pub enum PackagedAudioSource {
    Signal(PackagedSignal),
    PerVariantPcm { patterns: Vec<PcmPattern> },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
pub enum PackagedSignal {
    Sawtooth,
    SawtoothDescending,
    Silence,
    Sine { freq_hz: f64 },
    Sweep { start_hz: f64, end_hz: f64 },
}

/// Unset fields fall back to [`PackagedAudioRequest`] defaults.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PackagedAudioVariantOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_audio_codec_opt"
    )]
    pub codec: Option<AudioCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<PcmPattern>,
    pub variant: usize,
}

mod serde_audio_codec_opt {
    use kithara::stream::AudioCodec;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::serde_audio_codec;

    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde with = module requires fn(&T, serializer)"
    )]
    pub(super) fn serialize<S>(value: &Option<AudioCodec>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(codec) => {
                #[derive(Serialize)]
                struct Wrap(#[serde(with = "serde_audio_codec")] AudioCodec);
                Wrap(*codec).serialize(serializer)
            }
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Option<AudioCodec>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Wrap(#[serde(with = "serde_audio_codec")] AudioCodec);
        Option::<Wrap>::deserialize(deserializer).map(|opt| opt.map(|wrap| wrap.0))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PackagedAudioRequest {
    #[serde(with = "serde_audio_codec")]
    pub codec: AudioCodec,
    #[serde(default, with = "serde_gapless_encoding")]
    pub gapless_encoding: GaplessEncoding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_rate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_delay: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_frame: Option<NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timescale: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trailing_delay: Option<NonZeroU32>,
    pub source: PackagedAudioSource,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variant_overrides: Vec<PackagedAudioVariantOverride>,
    pub channels: u16,
    pub sample_rate: u32,
}

/// First matching rule wins; `Some` fields are combined with AND.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct DelayRule {
    pub segment_eq: Option<usize>,
    pub segment_gte: Option<usize>,
    pub variant: Option<usize>,
    pub delay_ms: u64,
}

impl DelayRule {
    #[must_use]
    pub const fn matches(&self, variant: usize, segment: usize) -> Option<u64> {
        if let Some(v) = self.variant
            && v != variant
        {
            return None;
        }
        if let Some(eq) = self.segment_eq
            && eq != segment
        {
            return None;
        }
        if let Some(gte) = self.segment_gte
            && segment < gte
        {
            return None;
        }
        Some(self.delay_ms)
    }
}

#[must_use]
pub fn eval_delay(rules: &[DelayRule], variant: usize, segment: usize) -> u64 {
    rules
        .iter()
        .find_map(|r| r.matches(variant, segment))
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HlsRouteKind {
    #[default]
    Master,
    Media,
    Init,
    Segment,
    Key,
}

/// Responds with `status` for matching requests to [`crate::HlsFixtureBuilder`].
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct HttpErrorRule {
    pub kind: HlsRouteKind,
    pub body: Option<String>,
    pub segment_eq: Option<usize>,
    /// Ignored for [`HlsRouteKind::Master`] and [`HlsRouteKind::Key`].
    pub variant: Option<usize>,
    pub status: u16,
}

impl HttpErrorRule {
    #[must_use]
    pub fn matches(
        &self,
        kind: HlsRouteKind,
        variant: Option<usize>,
        segment: Option<usize>,
    ) -> bool {
        if self.kind != kind {
            return false;
        }
        if let Some(rv) = self.variant
            && let Some(av) = variant
            && rv != av
        {
            return false;
        }
        if let Some(re) = self.segment_eq
            && let Some(seg) = segment
            && re != seg
        {
            return false;
        }
        true
    }
}

#[must_use]
pub fn eval_http_error(
    rules: &[HttpErrorRule],
    kind: HlsRouteKind,
    variant: Option<usize>,
    segment: Option<usize>,
) -> Option<&HttpErrorRule> {
    rules.iter().find(|r| r.matches(kind, variant, segment))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct EncryptionRequest {
    /// When `None`, derived from segment sequence.
    pub iv_hex: Option<String>,
    pub key_hex: String,
}

#[must_use]
pub fn generate_segment(variant: usize, segment: usize, size: usize) -> Vec<u8> {
    let prefix = format!("V{variant}-SEG-{segment}:");
    let mut data = prefix.into_bytes();
    data.extend(b"TEST_SEGMENT_DATA");
    if data.len() < size {
        data.resize(size, 0xff);
    }
    data
}

/// Layout: `[init_data][media_seg_0][media_seg_1]...[media_seg_N]`.
#[must_use]
pub fn expected_byte_at_test_pattern(
    variant: usize,
    offset: u64,
    init_len: u64,
    segment_size: usize,
) -> u8 {
    if offset < init_len {
        return 0;
    }

    let media_offset = offset - init_len;
    let seg_idx = (media_offset / segment_size as u64) as usize;
    let off_in_seg = (media_offset % segment_size as u64) as usize;

    let prefix = format!("V{variant}-SEG-{seg_idx}:TEST_SEGMENT_DATA");
    let prefix_bytes = prefix.as_bytes();

    if off_in_seg < prefix_bytes.len() {
        prefix_bytes[off_in_seg]
    } else {
        0xff
    }
}

#[cfg(test)]
mod tests {
    use kithara;
    use kithara_test_fixtures::signal;

    use super::*;

    #[kithara::test]
    fn packaged_audio_codec_json_uses_snake_case_strings() {
        let value = serde_json::json!({
            "codec": "aac_lc",
            "sample_rate": 44100,
            "channels": 2,
            "source": { "Signal": "Sawtooth" }
        });
        let req: PackagedAudioRequest = serde_json::from_value(value).unwrap();
        assert_eq!(req.codec, AudioCodec::AacLc);
        assert_eq!(req.sample_rate, 44100);
        assert_eq!(req.channels, 2);
        assert_eq!(req.encoder_delay, None);
        assert_eq!(req.trailing_delay, None);
    }

    #[kithara::test]
    fn packaged_audio_sine_signal_json_roundtrips() {
        let value = serde_json::json!({
            "codec": "aac_lc",
            "sample_rate": 44100,
            "channels": 2,
            "source": { "Signal": { "Sine": { "freq_hz": 440.0 } } }
        });
        let req: PackagedAudioRequest = serde_json::from_value(value).unwrap();
        assert_eq!(req.codec, AudioCodec::AacLc);
        assert!(req.start_frame.is_none());
        assert!(matches!(
            req.source,
            PackagedAudioSource::Signal(PackagedSignal::Sine { freq_hz: 440.0 })
        ));
    }

    #[kithara::test]
    fn packaged_audio_start_frame_roundtrips() {
        let value = serde_json::json!({
            "codec": "aac_lc",
            "sample_rate": 44100,
            "channels": 2,
            "start_frame": 123,
            "source": { "Signal": { "Sine": { "freq_hz": 440.0 } } }
        });
        let req: PackagedAudioRequest = serde_json::from_value(value).unwrap();
        assert_eq!(
            req.start_frame,
            NonZeroU32::new(123),
            "start_frame JSON number maps to NonZero"
        );

        let encoded = serde_json::to_value(&req).unwrap();
        assert_eq!(encoded["start_frame"], 123);
    }

    #[kithara::test]
    fn packaged_audio_gapless_fields_roundtrip() {
        let value = serde_json::json!({
            "codec": "aac_lc",
            "sample_rate": 48000,
            "channels": 2,
            "encoder_delay": 2112,
            "trailing_delay": 960,
            "source": { "Signal": "Sawtooth" }
        });
        let req: PackagedAudioRequest = serde_json::from_value(value).unwrap();
        assert_eq!(req.encoder_delay, NonZeroU32::new(2_112));
        assert_eq!(req.trailing_delay, NonZeroU32::new(960));

        let encoded = serde_json::to_value(&req).unwrap();
        assert_eq!(encoded["encoder_delay"], 2_112);
        assert_eq!(encoded["trailing_delay"], 960);
    }

    #[kithara::test]
    fn delay_rule_matches_variant_and_segment_gte() {
        let rule = DelayRule {
            variant: Some(0),
            segment_gte: Some(3),
            delay_ms: 500,
            ..Default::default()
        };
        assert_eq!(rule.matches(0, 2), None);
        assert_eq!(rule.matches(0, 3), Some(500));
        assert_eq!(rule.matches(0, 10), Some(500));
        assert_eq!(rule.matches(1, 5), None);
    }

    #[kithara::test]
    fn eval_delay_first_match_wins() {
        let rules = vec![
            DelayRule {
                variant: Some(0),
                segment_gte: Some(3),
                delay_ms: 500,
                ..Default::default()
            },
            DelayRule {
                delay_ms: 10,
                ..Default::default()
            },
        ];
        assert_eq!(eval_delay(&rules, 0, 5), 500);
        assert_eq!(eval_delay(&rules, 1, 0), 10);
        assert_eq!(eval_delay(&rules, 0, 0), 10);
    }

    #[kithara::test]
    fn generate_segment_has_correct_prefix() {
        let data = generate_segment(1, 2, 100);
        assert!(data.starts_with(b"V1-SEG-2:TEST_SEGMENT_DATA"));
        assert_eq!(data.len(), 100);
        assert_eq!(data[99], 0xff);
    }

    #[kithara::test]
    fn wav_init_header_is_44_bytes() {
        let header = signal::header(44100, 2, None);
        assert_eq!(header.len(), 44);
        assert!(header.starts_with(b"RIFF"));
    }
}
