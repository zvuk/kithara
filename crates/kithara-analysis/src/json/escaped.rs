use serde::de::IgnoredAny;

use super::{
    AnalysisJsonError::{self, Invalid},
    planes::Planes,
};

/// Serde borrows plain data strings. Check escaped payloads before its
/// string reader can expand them into scratch storage.
pub(super) fn check(input: &str) -> Result<(), AnalysisJsonError> {
    if !input.contains('\\') {
        return Ok(());
    }
    check_depth(input)?;
    fields(input, |name, value| match name {
        "energy" => check_planes(value, Planes::Energy),
        "waveform" => check_planes(value, Planes::Waveform),
        _ => Ok(()),
    })
}

/// Bound the container stack used by Serde when it skips a value.
fn check_depth(input: &str) -> Result<(), AnalysisJsonError> {
    const MAX_DEPTH: usize = 128;
    let mut depth = 0_usize;
    let mut quoted = false;
    let mut bytes = input.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if quoted => {
                bytes.next().ok_or(Invalid("escape"))?;
            }
            b'"' => quoted = !quoted,
            b'[' | b'{' if !quoted => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(AnalysisJsonError::TooLarge);
                }
            }
            b']' | b'}' if !quoted => depth = depth.checked_sub(1).ok_or(Invalid("nesting"))?,
            _ => {}
        }
    }
    Ok(())
}

fn check_planes(input: &str, planes: Planes) -> Result<(), AnalysisJsonError> {
    let mut count = None;
    let mut data = None;
    fields(input, |name, value| {
        match name {
            "count" if count.is_none() => {
                count = Some(value.parse::<usize>().map_err(|_| Invalid("count"))?);
            }
            "data" if data.is_none() => data = Some(value),
            "count" | "data" => return Err(Invalid("duplicate plane field")),
            _ => {}
        }
        Ok(())
    })?;
    let (_, encoded, padding) = planes.size(count.ok_or(Invalid("count"))?)?;
    let raw = data
        .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
        .ok_or(Invalid("data"))?;
    if raw.contains('\\') {
        check_length(raw, encoded, padding)?;
    }
    Ok(())
}

fn check_length(mut raw: &str, expected: usize, padding: usize) -> Result<(), AnalysisJsonError> {
    let mut length = 0;
    let mut suffix = 0;
    while !raw.is_empty() {
        let byte = if let Some(rest) = raw.strip_prefix("\\u") {
            const HEX_DIGITS: usize = 4;
            const HEX_RADIX: u32 = 16;
            let (digits, tail) = rest.split_at_checked(HEX_DIGITS).ok_or(Invalid("data"))?;
            raw = tail;
            u8::from_str_radix(digits, HEX_RADIX).map_err(|_| Invalid("data"))?
        } else if let Some(rest) = raw.strip_prefix("\\/") {
            raw = rest;
            b'/'
        } else {
            let (first, rest) = raw.split_at_checked(1).ok_or(Invalid("data"))?;
            raw = rest;
            first.as_bytes()[0]
        };
        if !byte.is_ascii() || byte == b'\\' {
            return Err(Invalid("data"));
        }
        length += 1;
        if length > expected {
            return Err(Invalid("base64 length"));
        }
        suffix = if byte == b'=' { suffix + 1 } else { 0 };
    }
    if length != expected || suffix != padding {
        return Err(Invalid("base64 length"));
    }
    Ok(())
}

fn fields<'input, F>(input: &'input str, mut visit: F) -> Result<(), AnalysisJsonError>
where
    F: FnMut(&str, &'input str) -> Result<(), AnalysisJsonError>,
{
    const MAX_KEY_BYTES: usize = 2 + 6 * "beat_confidence".len();
    let mut rest = input
        .trim_start()
        .strip_prefix('{')
        .ok_or(Invalid("object"))?;
    loop {
        rest = rest.trim_start();
        if rest.starts_with('}') {
            return Ok(());
        }
        let key = token(&mut rest)?;
        if key.len() > MAX_KEY_BYTES {
            return Err(Invalid("field name"));
        }
        let name: String = serde_json::from_str(key)?;
        rest = rest
            .trim_start()
            .strip_prefix(':')
            .ok_or(Invalid("field"))?
            .trim_start();
        visit(&name, token(&mut rest)?)?;
        rest = rest.trim_start();
        if rest.starts_with('}') {
            return Ok(());
        }
        rest = rest.strip_prefix(',').ok_or(Invalid("object"))?;
    }
}

/// Skip one value with the JSON reader's non-materializing string path.
fn token<'input>(rest: &mut &'input str) -> Result<&'input str, AnalysisJsonError> {
    let input = *rest;
    let mut reader = serde_json::Deserializer::from_str(input).into_iter::<IgnoredAny>();
    reader.next().ok_or(Invalid("value"))??;
    let (value, tail) = input.split_at(reader.byte_offset());
    *rest = tail;
    Ok(value)
}
