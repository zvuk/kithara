use std::str::FromStr;

use http::StatusCode;
use url::Url;

use crate::{
    error::{NetError, NetResult},
    types::{Headers, RangeSpec},
};

/// An inclusive HTTP `Content-Range` in bytes. A star means the total is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct ContentRange {
    #[field(get(copy))]
    start: u64,
    #[field(get(copy))]
    end: u64,
    #[field(get(copy))]
    total: Option<u64>,
}

impl FromStr for ContentRange {
    type Err = NetError;

    fn from_str(raw: &str) -> NetResult<Self> {
        let invalid = || NetError::Decode(format!("invalid content-range: {raw}"));
        let number = |value: &str| {
            let digits = value.trim();
            if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid());
            }
            digits.parse::<u64>().map_err(|_| invalid())
        };
        let (unit, value) = raw.trim().split_once(' ').ok_or_else(invalid)?;
        if !unit.eq_ignore_ascii_case("bytes") {
            return Err(invalid());
        }
        let (interval, total) = value.split_once('/').ok_or_else(invalid)?;
        let (start, end) = interval.split_once('-').ok_or_else(invalid)?;
        let start = number(start)?;
        let end = number(end)?;
        let total = match total.trim() {
            "*" => None,
            value => Some(number(value)?),
        };
        if end < start || total.is_some_and(|size| end >= size) {
            return Err(invalid());
        }
        Ok(Self { start, end, total })
    }
}

#[derive(Clone)]
pub(crate) struct ResponseRange {
    pub(crate) resume: RangeSpec,
    pub(crate) total: Option<u64>,
    pub(crate) span: Option<u64>,
}

impl ResponseRange {
    pub(crate) fn whole(headers: &Headers) -> Self {
        Self {
            resume: RangeSpec::new(0, None),
            total: headers.get("content-length").and_then(|v| v.parse().ok()),
            span: None,
        }
    }

    pub(crate) fn describe(
        status: StatusCode,
        requested: Option<RangeSpec>,
        headers: &Headers,
        url: &Url,
    ) -> NetResult<Self> {
        match (requested, status) {
            (Some(request), StatusCode::PARTIAL_CONTENT) => Self::partial(request, headers, url),
            (Some(request), status) if status != StatusCode::OK => Err(NetError::Decode(format!(
                "range request {request} for {url} returned HTTP {status}"
            ))),
            (request, _) => {
                if headers.get("content-range").is_some() {
                    return Err(NetError::Decode(format!(
                        "full response for {url} included content-range"
                    )));
                }
                let mut response = Self::whole(headers);
                if let Some(request) = request {
                    if response.total.is_some_and(|total| total < request.start) {
                        return Err(NetError::Decode(format!(
                            "full response for {url} ends before {request}"
                        )));
                    }
                    response.resume.start = request.start;
                }
                Ok(response)
            }
        }
    }

    fn partial(request: RangeSpec, headers: &Headers, url: &Url) -> NetResult<Self> {
        let raw = headers.get("content-range").ok_or_else(|| {
            NetError::Decode(format!("partial response for {url} omitted content-range"))
        })?;
        let range: ContentRange = raw.parse()?;
        let total = range.total.ok_or_else(|| {
            NetError::Decode(format!("partial response for {url} omitted the total size"))
        })?;
        if range.start != request.start || request.end.is_some_and(|end| range.end > end) {
            return Err(NetError::Decode(format!(
                "partial response for range {request} at {url} returned content-range {raw}"
            )));
        }
        let span = range.end - range.start + 1;
        let length = headers.get("content-length").ok_or_else(|| {
            NetError::Decode(format!("partial response for {url} omitted content-length"))
        })?;
        if length.parse::<u64>() != Ok(span) {
            return Err(NetError::Decode(format!(
                "partial response for {url} declared {length} bytes for span {span}"
            )));
        }
        Ok(Self {
            resume: request,
            total: Some(total),
            span: Some(span),
        })
    }

    pub(crate) fn expected_len(&self) -> Option<u64> {
        self.span
            .or_else(|| self.total.map(|total| total - self.resume.start))
    }
}
