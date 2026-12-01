use std::{fmt, path::PathBuf};

use kithara::{
    net::Headers,
    play::{ArtifactRequest, BeatGridSource, ResourceSrc},
};
use url::Url;

use crate::types::{FfiBeatGridFormat, FfiBeatGridSource};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GridSourceError {
    RelativePath,
    InvalidUrl,
    UnsupportedScheme,
}

impl AsRef<str> for GridSourceError {
    fn as_ref(&self) -> &str {
        match self {
            Self::RelativePath => "a beat-grid file needs an absolute path",
            Self::InvalidUrl => "a beat-grid API needs a valid absolute URL",
            Self::UnsupportedScheme => "a beat-grid API needs an HTTP(S) URL",
        }
    }
}

impl fmt::Display for GridSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_ref())
    }
}

impl std::error::Error for GridSourceError {}

pub(crate) fn source(
    input: FfiBeatGridSource,
    recording: String,
) -> Result<BeatGridSource, GridSourceError> {
    let (src, format, headers) = match input {
        FfiBeatGridSource::File { path, format } => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err(GridSourceError::RelativePath);
            }
            (ResourceSrc::Path(path), format, None)
        }
        FfiBeatGridSource::Url {
            url,
            format,
            headers,
        } => {
            let url = Url::parse(&url).map_err(|_| GridSourceError::InvalidUrl)?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(GridSourceError::UnsupportedScheme);
            }
            let mut explicit = Headers::default();
            for (name, value) in headers {
                explicit.insert(name, value);
            }
            (ResourceSrc::Url(url), format, Some(explicit))
        }
        FfiBeatGridSource::Json { value } => return Ok(BeatGridSource::Json(value)),
    };
    let request = ArtifactRequest { src, headers };
    Ok(match format {
        FfiBeatGridFormat::TrackAnalysisBinary => BeatGridSource::Analysis {
            request,
            token: recording.into(),
        },
        FfiBeatGridFormat::BeatGridJson => BeatGridSource::Grid(request),
    })
}
