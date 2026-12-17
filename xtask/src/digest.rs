use std::{fs::File, io::Read as _, path::Path};

use anyhow::{Context, Result};

/// Streaming hex SHA-256 of the file at `path`.
///
/// # Errors
/// Returns an error when `path` cannot be opened or read.
pub(crate) fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};

    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("hashing {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// True when `value` is a 64-character lowercase or uppercase hex SHA-256 digest.
#[must_use]
pub(crate) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[must_use]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_sha256_hashes_file_bytes() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("payload");
        std::fs::write(&path, b"abc").expect("write payload");

        let digest = file_sha256(&path).expect("hash payload");

        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
