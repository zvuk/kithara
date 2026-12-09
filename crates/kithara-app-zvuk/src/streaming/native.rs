use std::{io, io::Error, path::Path};

/// Writes `value` to `path` when given, otherwise reads the stored preference;
/// a missing file reads as adaptive streaming on.
pub(super) fn persisted(path: &Path, value: Option<bool>) -> io::Result<bool> {
    if let Some(value) = value {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(file.as_file_mut(), &value)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(value)
    } else {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| {
                Error::new(
                    io::ErrorKind::InvalidData,
                    "expected a boolean streaming preference",
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }
}
