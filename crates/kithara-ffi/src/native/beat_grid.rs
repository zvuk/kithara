use std::path::PathBuf;

use kithara::{
    net::Headers,
    play::{ArtifactRequest, BeatGridSource, ResourceSrc},
};
use url::Url;

use crate::types::{FfiBeatGridFormat, FfiBeatGridSource};

pub(super) fn source(
    input: &FfiBeatGridSource,
    recording: String,
) -> Result<BeatGridSource, String> {
    let (src, format, headers) = match input {
        FfiBeatGridSource::File { path, format } => {
            let path = PathBuf::from(path);
            if !path.is_absolute() {
                return Err("a beat-grid file needs an absolute path".to_owned());
            }
            (ResourceSrc::Path(path), format, None)
        }
        FfiBeatGridSource::Url {
            url,
            format,
            headers,
        } => {
            let url = Url::parse(url).map_err(|error| error.to_string())?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err("a beat-grid API needs an HTTP(S) URL".to_owned());
            }
            let mut explicit = Headers::default();
            for (name, value) in headers {
                explicit.insert(name.clone(), value.clone());
            }
            (ResourceSrc::Url(url), format, Some(explicit))
        }
        FfiBeatGridSource::Json { value } => return Ok(BeatGridSource::Json(value.clone())),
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
