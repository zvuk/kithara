pub(crate) const OFFLINE_CHUNK_BYTES: u64 = 16 * 1024;
pub(crate) const DISCRIMINATOR_DOMAIN: &[u8] = b"kithara.play.query-discriminator.v1\0";
pub(crate) const IDENTITY_DOMAIN: &[u8] = b"kithara.play.query-identity.v1\0";

/// Maximum bytes inspected to classify an HTTP source.
#[cfg(test)]
pub(crate) const PROBE_PREFIX_BYTES: usize = kithara_source::PROBE_PREFIX_BYTES;

#[cfg(test)]
pub(crate) const BLOCK_FRAMES: usize = 512;

#[cfg(test)]
pub(crate) const SAMPLE_RATE: u32 = 44_100;

#[cfg(test)]
pub(crate) const DROPPED_AFTER_CANCEL: u8 = 2;

#[cfg(test)]
pub(crate) const DROPPED_BEFORE_CANCEL: u8 = 1;

#[cfg(test)]
pub(crate) const NOT_DROPPED: u8 = 0;

#[cfg(test)]
pub(crate) const RATE_RING_PACKETS: usize = 16;

/// Upper bound on the ticks that fill a lane. A filled ring stops progress
/// far sooner, so the bound only turns a livelock into a failure.
#[cfg(test)]
pub(crate) const FILL_TICKS: usize = 1_024;

/// Error-chain links a failure classifier inspects, so a malformed cycle ends.
pub(crate) const SOURCE_FAILURE_CHAIN_DEPTH: usize = 64;
