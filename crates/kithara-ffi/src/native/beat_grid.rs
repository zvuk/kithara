use std::path::PathBuf;

use kithara::{
    net::Headers,
    play::{ArtifactRequest, BeatGridSource, ResourceSrc},
};
use url::Url;

use crate::types::{FfiBeatGridFormat, FfiBeatGridSource};

#[derive(Clone, Copy, Debug, derive_more::Display, derive_more::Error, Eq, PartialEq)]
pub(crate) enum GridSourceError {
    #[display("a beat-grid file needs an absolute path")]
    RelativePath,
    #[display("a beat-grid API needs a valid absolute URL")]
    InvalidUrl,
    #[display("a beat-grid API needs an HTTP(S) URL")]
    UnsupportedScheme,
}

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
