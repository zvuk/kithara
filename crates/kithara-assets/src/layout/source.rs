#![forbid(unsafe_code)]

use std::path::PathBuf;

use sha2::{Digest, Sha256};
use url::Url;

pub(crate) use self::platform::local_root;
use crate::consts;

/// Logical asset whose resources share one cache lifecycle and root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AssetSource {
    /// Network asset identified by a canonical URL and optional discriminator.
    Remote {
        /// Source URL. Query and fragment do not affect the default root.
        url: Url,
        /// Explicit identity when the canonical URL alone is insufficient.
        discriminator: Option<String>,
    },
    /// Local asset identified by its absolute lexical path.
    Local {
        /// Absolute path, hashed without canonicalization or filesystem I/O.
        path: PathBuf,
    },
}

/// Incremental length-prefixed SHA-256 hasher producing truncated layout digests.
#[derive(Clone, Debug)]
pub struct LayoutHasher {
    hasher: Sha256,
}

impl LayoutHasher {
    /// Start a digest seeded with a domain prefix.
    #[must_use]
    pub fn new(domain: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(domain);
        Self { hasher }
    }

    /// Finalize the digest and encode the truncated layout hex key.
    #[must_use]
    pub fn finish(self) -> String {
        let hash = self.hasher.finalize();
        hex::encode(&hash[..consts::HASH_BYTES])
    }

    /// Feed raw domain or discriminator bytes without a length prefix.
    pub fn update_bytes(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    /// Feed a length-prefixed byte field.
    pub fn update_field(&mut self, value: &[u8]) {
        self.update_len(value.len());
        self.hasher.update(value);
    }

    /// Feed a count or byte length encoded as big-endian `u64`.
    pub fn update_len(&mut self, value: usize) {
        self.hasher
            .update(u64::try_from(value).unwrap_or(u64::MAX).to_be_bytes());
    }
}

pub(crate) fn remote_root(url: &Url, discriminator: Option<&str>) -> String {
    let canonical = canonical_remote(url);
    discriminator.map_or_else(
        || LayoutHasher::new(canonical.as_bytes()).finish(),
        |discriminator| {
            let mut hasher = LayoutHasher::new(consts::REMOTE_DOMAIN);
            hasher.update_field(canonical.as_bytes());
            hasher.update_field(discriminator.as_bytes());
            hasher.finish()
        },
    )
}

fn canonical_remote(url: &Url) -> String {
    let mut canonical = url.clone();
    canonical.set_query(None);
    canonical.set_fragment(None);
    canonical.to_string()
}

/// Off Windows a path hashes as its encoded bytes: raw bytes on unix, UTF-8 on wasm.
#[cfg(not(windows))]
mod platform {
    use std::path::Path;

    use super::LayoutHasher;
    use crate::consts;

    pub(crate) fn local_root(path: &Path) -> String {
        let mut hasher = LayoutHasher::new(consts::LOCAL_UNIX_DOMAIN);
        hasher.update_field(path.as_os_str().as_encoded_bytes());
        hasher.finish()
    }
}

/// Windows hashes a path as its UTF-16 units, little-endian, under a domain of its own.
#[cfg(windows)]
mod platform {
    use std::{os::windows::ffi::OsStrExt, path::Path};

    use super::LayoutHasher;
    use crate::consts;

    pub(crate) fn local_root(path: &Path) -> String {
        let byte_len = path.as_os_str().encode_wide().count().saturating_mul(2);
        let mut hasher = LayoutHasher::new(consts::LOCAL_WINDOWS_DOMAIN);
        hasher.update_len(byte_len);
        for unit in path.as_os_str().encode_wide() {
            hasher.update_bytes(&unit.to_le_bytes());
        }
        hasher.finish()
    }
}
