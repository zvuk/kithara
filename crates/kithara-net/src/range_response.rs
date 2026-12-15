use url::Url;

use crate::{
    error::{NetError, NetResult},
    types::{Headers, RangeSpec},
};

mod consts {
    pub(super) const OK: u16 = 200;
    pub(super) const PARTIAL_CONTENT: u16 = 206;
    pub(super) const SUCCESS_END: u16 = 300;
}

/// Parsed HTTP `Content-Range` byte interval and optional representation size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct ContentRange {
    total: Option<u64>,
    end: u64,
    start: u64,
}

impl ContentRange {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let (unit, value) = raw.trim().split_once(' ')?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return None;
        }
        let (interval, total) = value.split_once('/')?;
        let (start, end) = interval.split_once('-')?;
        let start = start.trim().parse::<u64>().ok()?;
        let end = end.trim().parse::<u64>().ok()?;
        if end < start {
            return None;
        }
        let total = total.trim();
        let total = match total {
            "*" => None,
            total => Some(total.parse::<u64>().ok()?),
        };
        Some(Self { total, end, start })
    }
}

pub(crate) fn accepts_response_status(status: u16, accept_partial: bool) -> bool {
    (consts::OK..consts::SUCCESS_END).contains(&status)
        && (accept_partial || status != consts::PARTIAL_CONTENT)
}

pub(crate) fn representation_total(partial: bool, headers: &Headers) -> Option<u64> {
    if partial {
        return headers
            .get("content-range")
            .and_then(ContentRange::parse)
            .and_then(|range| range.total);
    }
    headers
        .get("content-length")
        .and_then(|length| length.parse().ok())
}

pub(crate) fn response_body_len(partial: bool, headers: &Headers) -> Option<u64> {
    match headers.get("content-length") {
        Some(length) => length.parse().ok(),
        None if partial => {
            let range = ContentRange::parse(headers.get("content-range")?)?;
            range.end.checked_sub(range.start)?.checked_add(1)
        }
        None => None,
    }
}

pub(crate) fn validate_range_response(
    status: u16,
    requested: Option<&RangeSpec>,
    headers: &Headers,
    url: &Url,
) -> NetResult<()> {
    let Some(requested) = requested else {
        return match headers.get("content-range") {
            Some(_) => Err(NetError::Decode(format!(
                "full response for {url} included content-range"
            ))),
            None => Ok(()),
        };
    };

    match status {
        consts::OK if headers.get("content-range").is_none() => Ok(()),
        consts::OK => Err(NetError::Decode(format!(
            "full response for range {requested} at {url} included content-range"
        ))),
        consts::PARTIAL_CONTENT => validate_partial_response(requested, headers, url),
        _ => Err(NetError::Decode(format!(
            "range request {requested} for {url} returned HTTP {status}; expected 200 or 206"
        ))),
    }
}

fn validate_partial_response(requested: &RangeSpec, headers: &Headers, url: &Url) -> NetResult<()> {
    let raw = headers.get("content-range").ok_or_else(|| {
        NetError::Decode(format!(
            "partial response for range {requested} at {url} omitted content-range"
        ))
    })?;
    let parsed = ContentRange::parse(raw).ok_or_else(|| {
        NetError::Decode(format!(
            "partial response for range {requested} at {url} had invalid content-range: {raw}"
        ))
    })?;
    let interval_matches = parsed.start == requested.start
        && requested.end.is_none_or(|end| parsed.end <= end)
        && parsed.total.is_some_and(|total| total > parsed.end);
    if !interval_matches {
        return Err(NetError::Decode(format!(
            "partial response for range {requested} at {url} returned content-range {raw}"
        )));
    }

    let span = parsed
        .end
        .checked_sub(parsed.start)
        .and_then(|span| span.checked_add(1))
        .ok_or_else(|| {
            NetError::Decode(format!(
                "partial response for range {requested} at {url} had overflowing content-range {raw}"
            ))
        })?;
    let Some(length) = headers.get("content-length") else {
        return Ok(());
    };
    let length = length.parse::<u64>().map_err(|_| {
        NetError::Decode(format!(
            "partial response for range {requested} at {url} had invalid content-length: {length}"
        ))
    })?;
    if length != span {
        return Err(NetError::Decode(format!(
            "partial response for range {requested} at {url} declared {length} bytes for span {span}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use url::Url;

    use super::{ContentRange, accepts_response_status, validate_range_response};
    use crate::{Headers, NetError, RangeSpec};

    fn test_url() -> Url {
        Url::parse("https://example.com/audio.bin").expect("test URL")
    }

    #[kithara::test(native)]
    fn content_range_parse_accepts_unknown_total() {
        assert_eq!(
            ContentRange::parse("bytes 8-15/*"),
            Some(ContentRange {
                total: None,
                end: 15,
                start: 8,
            })
        );
    }

    #[kithara::test(native)]
    fn content_range_parse_accepts_valid_range() {
        assert_eq!(
            ContentRange::parse("bytes 0-15/60"),
            Some(ContentRange {
                total: Some(60),
                end: 15,
                start: 0,
            })
        );
    }

    #[kithara::test(native)]
    fn content_range_parse_is_case_insensitive_for_bytes() {
        assert_eq!(
            ContentRange::parse("BYTES 0-15/60"),
            Some(ContentRange {
                total: Some(60),
                end: 15,
                start: 0,
            })
        );
    }

    #[kithara::test(native)]
    fn content_range_parse_rejects_inverted_range() {
        assert_eq!(ContentRange::parse("bytes 15-0/60"), None);
    }

    #[kithara::test(native)]
    fn content_range_parse_rejects_non_bytes_unit() {
        assert_eq!(ContentRange::parse("items 0-15/60"), None);
    }

    #[kithara::test(native)]
    fn content_range_parse_trims_extra_whitespace() {
        assert_eq!(
            ContentRange::parse("  bytes  0 - 3 / 8  "),
            Some(ContentRange {
                total: Some(8),
                end: 3,
                start: 0,
            })
        );
    }

    #[kithara::test(native)]
    fn partial_status_requires_range_permission() {
        assert!(accepts_response_status(200, false));
        assert!(accepts_response_status(206, true));
        assert!(!accepts_response_status(206, false));
        assert!(!accepts_response_status(404, true));
    }

    #[kithara::test(native)]
    fn partial_range_requires_content_range() {
        let mut headers = Headers::default();
        headers.insert("content-length", "16");
        let range = RangeSpec::new(0, Some(15));

        assert!(matches!(
            validate_range_response(206, Some(&range), &headers, &test_url()),
            Err(NetError::Decode(_))
        ));
    }

    #[kithara::test(native)]
    fn partial_range_accepts_content_range_without_content_length() {
        let mut headers = Headers::default();
        headers.insert("content-range", "bytes 0-3/8");
        let range = RangeSpec::new(0, Some(3));

        assert!(validate_range_response(206, Some(&range), &headers, &test_url()).is_ok());
    }

    #[kithara::test(native)]
    fn full_response_may_ignore_range() {
        let mut headers = Headers::default();
        headers.insert("content-length", "60");
        let range = RangeSpec::new(0, Some(15));

        assert!(validate_range_response(200, Some(&range), &headers, &test_url()).is_ok());
    }

    #[kithara::test(native)]
    fn partial_range_accepts_content_range() {
        let mut headers = Headers::default();
        headers.insert("content-length", "16");
        headers.insert("content-range", "bytes 0-15/60");
        let range = RangeSpec::new(0, Some(15));

        assert!(validate_range_response(206, Some(&range), &headers, &test_url()).is_ok());
    }

    #[kithara::test(native)]
    fn partial_range_rejects_an_unknown_total() {
        let mut headers = Headers::default();
        headers.insert("content-length", "8");
        headers.insert("content-range", "bytes 8-15/*");
        let range = RangeSpec::new(8, Some(15));

        assert!(matches!(
            validate_range_response(206, Some(&range), &headers, &test_url()),
            Err(NetError::Decode(_))
        ));
    }

    #[kithara::test(native)]
    fn full_response_rejects_content_range() {
        let mut headers = Headers::default();
        headers.insert("content-length", "60");
        headers.insert("content-range", "bytes 0-15/60");
        let range = RangeSpec::new(0, Some(15));

        assert!(matches!(
            validate_range_response(200, Some(&range), &headers, &test_url()),
            Err(NetError::Decode(_))
        ));
    }

    #[kithara::test(native)]
    fn resumed_range_rejects_a_different_interval() {
        let mut headers = Headers::default();
        headers.insert("content-length", "8");
        headers.insert("content-range", "bytes 0-7/60");
        let range = RangeSpec::new(8, Some(15));

        assert!(matches!(
            validate_range_response(206, Some(&range), &headers, &test_url()),
            Err(NetError::Decode(_))
        ));
    }

    #[kithara::test(native)]
    fn partial_range_rejects_an_inconsistent_span() {
        let mut headers = Headers::default();
        headers.insert("content-length", "7");
        headers.insert("content-range", "bytes 8-15/60");
        let range = RangeSpec::new(8, Some(15));

        assert!(matches!(
            validate_range_response(206, Some(&range), &headers, &test_url()),
            Err(NetError::Decode(_))
        ));
    }

    #[kithara::test(native)]
    fn range_request_rejects_other_success_statuses() {
        let range = RangeSpec::new(0, Some(15));

        assert!(matches!(
            validate_range_response(204, Some(&range), &Headers::default(), &test_url()),
            Err(NetError::Decode(_))
        ));
    }
}
