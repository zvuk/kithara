use std::{fs::File, io::Read as _, path::Path};

use anyhow::{Context as _, Result, bail};

/// Read a UTF-8 artifact whose byte length must not exceed `max_bytes`.
///
/// # Errors
///
/// Returns an error if the file cannot be opened or read, exceeds `max_bytes`,
/// or does not contain valid UTF-8.
pub fn read_bounded_utf8(path: &Path, max_bytes: u64, artifact: &str) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("open {artifact} at {}", path.display()))?;
    let length = file
        .metadata()
        .with_context(|| format!("read {artifact} metadata at {}", path.display()))?
        .len();
    if length > max_bytes {
        bail!(
            "{artifact} exceeds the deterministic limit of {max_bytes} bytes (observed {length}); the raw artifact was left untouched"
        );
    }
    let capacity = usize::try_from(length).context("artifact length does not fit in memory")?;
    let max_capacity =
        usize::try_from(max_bytes).context("artifact byte limit does not fit in memory")?;
    let read_capacity = capacity
        .checked_add(1)
        .context("artifact read capacity overflow")?;
    let mut bytes = Vec::with_capacity(read_capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {artifact} at {}", path.display()))?;
    if bytes.len() > max_capacity {
        bail!(
            "{artifact} exceeds the deterministic limit of {max_bytes} bytes; the raw artifact was left untouched"
        );
    }
    String::from_utf8(bytes).with_context(|| format!("{artifact} is not UTF-8"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::read_bounded_utf8;

    #[test]
    fn bounded_reader_rejects_oversized_artifact_without_modifying_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("artifact");
        fs::write(&path, "12345").expect("write fixture");

        let error = read_bounded_utf8(&path, 4, "fixture").expect_err("oversize must fail");

        assert!(
            error.to_string().contains("deterministic limit"),
            "{error:?}"
        );
        assert_eq!(fs::read_to_string(path).expect("read fixture"), "12345");
    }
}
