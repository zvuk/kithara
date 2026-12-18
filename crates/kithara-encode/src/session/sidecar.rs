//! Deterministic `.cue` sheet and JSON chapter sidecar projection.

use std::fmt::Write as _;

use super::CodecTiming;
use crate::{EncodeError, EncodeResult};

/// Sidecar document produced for one continuous mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SidecarFormat {
    /// A CD-style cue sheet with audible and coded frame remarks.
    Cue,
    /// Pretty-printed JSON chapters in a fixed key order.
    JsonChapters,
}

/// One mix entry projected into a cue track or a JSON chapter.
#[derive(Clone, Debug, PartialEq, Eq, bon::Builder)]
#[non_exhaustive]
pub struct MixTrackEntry {
    /// Artist shown for this entry.
    pub artist: Option<String>,
    /// Title shown for this entry.
    pub title: Option<String>,
    /// Audible input frame where this entry starts.
    pub session_frame: u64,
}

/// Inputs for [`project_mix_sidecar`].
#[derive(Clone, Debug, PartialEq, Eq, bon::Builder)]
#[non_exhaustive]
pub struct MixSidecarSpec {
    /// Performer of the whole mix.
    pub mix_performer: Option<String>,
    /// Title of the whole mix.
    pub mix_title: Option<String>,
    /// Document shape to emit.
    pub format: SidecarFormat,
    /// File name recorded in the sidecar. Not opened or read.
    pub audio_file: String,
    /// Entries in audible order. Empty when the builder omits them.
    #[builder(default)]
    pub tracks: Vec<MixTrackEntry>,
}

/// Project `spec` into a cue sheet or a JSON chapter list.
///
/// Cue `INDEX` times and JSON `start_ms` values use the audible
/// `session_frame`. `coded_frame` is [`CodecTiming::audible_frame_to_decoded`].
/// JSON keys stay in a fixed order and optional mix strings are omitted when
/// absent. Chapter `title` and `artist` are JSON `null` when absent.
///
/// # Errors
///
/// Returns [`EncodeError::InvalidInput`] when `sample_rate` is zero,
/// `audio_file` is empty, track start frames move backwards, a start frame
/// passes `timing.input_frames` (when that count is non-zero), or a coded
/// frame or CD index cannot be represented.
pub fn project_mix_sidecar(
    spec: &MixSidecarSpec,
    sample_rate: u32,
    timing: CodecTiming,
) -> EncodeResult<String> {
    if sample_rate == 0 {
        return Err(EncodeError::InvalidInput(
            "sample_rate must be > 0, got 0".to_owned(),
        ));
    }
    if spec.audio_file.is_empty() {
        return Err(EncodeError::InvalidInput(
            "audio_file must be non-empty".to_owned(),
        ));
    }
    validate_tracks(&spec.tracks, timing)?;
    match spec.format {
        SidecarFormat::Cue => project_cue(spec, sample_rate, timing),
        SidecarFormat::JsonChapters => project_json(spec, sample_rate, timing),
    }
}

fn validate_tracks(tracks: &[MixTrackEntry], timing: CodecTiming) -> EncodeResult<()> {
    let mut previous = None;
    for track in tracks {
        ensure_track(previous, track, timing)?;
        previous = Some(track.session_frame);
    }
    Ok(())
}

fn ensure_track(
    previous: Option<u64>,
    track: &MixTrackEntry,
    timing: CodecTiming,
) -> EncodeResult<()> {
    if let Some(start) = previous
        && track.session_frame < start
    {
        return Err(EncodeError::InvalidInput(
            "mix tracks must be non-decreasing in session_frame".to_owned(),
        ));
    }
    if timing.input_frames > 0 && track.session_frame > timing.input_frames {
        return Err(EncodeError::InvalidInput(format!(
            "mix track session_frame {} exceeds input_frames {}",
            track.session_frame, timing.input_frames
        )));
    }
    coded_frame(timing, track.session_frame)?;
    Ok(())
}

fn coded_frame(timing: CodecTiming, session_frame: u64) -> EncodeResult<u64> {
    timing
        .audible_frame_to_decoded(session_frame)
        .ok_or_else(|| {
            EncodeError::InvalidInput(format!(
                "coded frame overflow for session_frame {session_frame}"
            ))
        })
}

fn project_cue(
    spec: &MixSidecarSpec,
    sample_rate: u32,
    timing: CodecTiming,
) -> EncodeResult<String> {
    let mut out = String::new();
    if let Some(performer) = &spec.mix_performer {
        out.push_str("PERFORMER ");
        push_quoted(&mut out, performer);
        out.push('\n');
    }
    if let Some(title) = &spec.mix_title {
        out.push_str("TITLE ");
        push_quoted(&mut out, title);
        out.push('\n');
    }
    push_cue_remarks(&mut out, sample_rate, timing);
    out.push_str("FILE ");
    push_quoted(&mut out, &spec.audio_file);
    out.push(' ');
    out.push_str(cue_file_type(&spec.audio_file));
    out.push('\n');
    for (offset, track) in spec.tracks.iter().enumerate() {
        push_cue_track(&mut out, offset, track, sample_rate, timing)?;
    }
    Ok(out)
}

fn push_cue_remarks(out: &mut String, sample_rate: u32, timing: CodecTiming) {
    let _ = writeln!(out, "REM SAMPLE_RATE {sample_rate}");
    let _ = writeln!(out, "REM INPUT_FRAMES {}", timing.input_frames);
    let _ = writeln!(
        out,
        "REM ENCODER_DELAY_FRAMES {}",
        timing.encoder_delay_frames
    );
    let _ = writeln!(
        out,
        "REM TRAILING_PADDING_FRAMES {}",
        timing.trailing_padding_frames
    );
}

fn push_cue_track(
    out: &mut String,
    offset: usize,
    track: &MixTrackEntry,
    sample_rate: u32,
    timing: CodecTiming,
) -> EncodeResult<()> {
    let number = track_number(offset)?;
    let coded = coded_frame(timing, track.session_frame)?;
    let index = cdda_index(track.session_frame, sample_rate)?;
    let _ = writeln!(out, "  TRACK {number:02} AUDIO");
    if let Some(title) = &track.title {
        out.push_str("    TITLE ");
        push_quoted(out, title);
        out.push('\n');
    }
    if let Some(artist) = &track.artist {
        out.push_str("    PERFORMER ");
        push_quoted(out, artist);
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "    REM AUDIBLE_FRAME {}\n    REM CODED_FRAME {coded}\n    INDEX 01 {index}",
        track.session_frame
    );
    Ok(())
}

fn project_json(
    spec: &MixSidecarSpec,
    sample_rate: u32,
    timing: CodecTiming,
) -> EncodeResult<String> {
    let mut out = String::from("{\n");
    push_json_string_field(&mut out, "audio_file", &spec.audio_file, true);
    if let Some(title) = &spec.mix_title {
        push_json_string_field(&mut out, "mix_title", title, false);
    }
    if let Some(performer) = &spec.mix_performer {
        push_json_string_field(&mut out, "mix_performer", performer, false);
    }
    push_json_raw_field(&mut out, "sample_rate", &sample_rate.to_string());
    push_json_raw_field(&mut out, "input_frames", &timing.input_frames.to_string());
    push_json_raw_field(
        &mut out,
        "encoder_delay_frames",
        &timing.encoder_delay_frames.to_string(),
    );
    push_json_raw_field(
        &mut out,
        "trailing_padding_frames",
        &timing.trailing_padding_frames.to_string(),
    );
    out.push_str(",\n  \"chapters\": [");
    if spec.tracks.is_empty() {
        out.push_str("]\n}\n");
        return Ok(out);
    }
    out.push('\n');
    for (offset, track) in spec.tracks.iter().enumerate() {
        if offset > 0 {
            out.push_str(",\n");
        }
        push_json_chapter(&mut out, offset, track, sample_rate, timing)?;
    }
    out.push_str("\n  ]\n}\n");
    Ok(out)
}

fn push_json_chapter(
    out: &mut String,
    offset: usize,
    track: &MixTrackEntry,
    sample_rate: u32,
    timing: CodecTiming,
) -> EncodeResult<()> {
    let number = track_number(offset)?;
    let coded = coded_frame(timing, track.session_frame)?;
    let start_ms = start_ms(track.session_frame, sample_rate)?;
    out.push_str("    {\n");
    let _ = write!(out, "      \"index\": {number},\n      \"title\": ");
    push_json_string_or_null(out, track.title.as_deref());
    out.push_str(",\n      \"artist\": ");
    push_json_string_or_null(out, track.artist.as_deref());
    let _ = write!(
        out,
        ",\n      \"audible_frame\": {},\n      \"coded_frame\": {coded},\n      \"start_ms\": {start_ms}\n    }}",
        track.session_frame
    );
    Ok(())
}

fn push_json_string_field(out: &mut String, key: &str, value: &str, first: bool) {
    if !first {
        out.push_str(",\n");
    }
    out.push_str("  \"");
    out.push_str(key);
    out.push_str("\": ");
    push_quoted(out, value);
}

fn push_json_raw_field(out: &mut String, key: &str, value: &str) {
    out.push_str(",\n  \"");
    out.push_str(key);
    out.push_str("\": ");
    out.push_str(value);
}

fn push_json_string_or_null(out: &mut String, value: Option<&str>) {
    match value {
        Some(text) => push_quoted(out, text),
        None => out.push_str("null"),
    }
}

fn track_number(offset: usize) -> EncodeResult<u64> {
    u64::try_from(offset)
        .ok()
        .and_then(|index| index.checked_add(1))
        .ok_or_else(|| EncodeError::InvalidInput("mix track index overflow".to_owned()))
}

fn start_ms(session_frame: u64, sample_rate: u32) -> EncodeResult<u128> {
    u128::from(session_frame)
        .checked_mul(1_000)
        .map(|numer| numer / u128::from(sample_rate))
        .ok_or_else(|| EncodeError::InvalidInput("chapter start_ms overflow".to_owned()))
}

fn cdda_index(session_frame: u64, sample_rate: u32) -> EncodeResult<String> {
    let denom = u128::from(sample_rate);
    let rounded = u128::from(session_frame)
        .checked_mul(75)
        .and_then(|numer| numer.checked_add(denom / 2))
        .map(|numer| numer / denom)
        .ok_or_else(|| EncodeError::InvalidInput("CUE index overflow".to_owned()))?;
    let frames = rounded % 75;
    let seconds_total = rounded / 75;
    let seconds = seconds_total % 60;
    let minutes = seconds_total / 60;
    Ok(format!("{minutes:02}:{seconds:02}:{frames:02}"))
}

fn cue_file_type(audio_file: &str) -> &'static str {
    match file_extension(audio_file) {
        Some(ext) if ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("wave") => "WAVE",
        _ => "MP3",
    }
}

fn file_extension(path: &str) -> Option<&str> {
    let (_, ext) = path.rsplit_once('.')?;
    if ext.is_empty() || ext.contains('/') || ext.contains('\\') {
        return None;
    }
    Some(ext)
}

fn push_quoted(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control.is_control() => push_control_escape(out, control),
            other => out.push(other),
        }
    }
    out.push('"');
}

fn push_control_escape(out: &mut String, control: char) {
    let Some(byte) = u8::try_from(u32::from(control)).ok() else {
        out.push(control);
        return;
    };
    const HEX: [u8; 16] = *b"0123456789ABCDEF";
    out.push_str("\\u00");
    out.push(char::from(HEX[usize::from(byte >> 4)]));
    out.push(char::from(HEX[usize::from(byte & 0x0f)]));
}
