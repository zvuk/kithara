use kithara_platform::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

/// Bands of the graphic EQ: a low shelf, eight peaks and a high shelf.
pub const BANDS: usize = 10;

/// The largest absolute sample of each band since the last read or the last
/// rest of the EQ, as `f32` bits. Non-negative floats order like their bits,
/// so `fetch_max` keeps the largest. Every access is `Relaxed`; a peak that
/// misses one read stays for the next.
type Peaks = Arc<[AtomicU32; BANDS]>;

/// Puts the band peaks of one graphic EQ where its [`BandLevelReader`] reads.
#[derive(Clone, Debug)]
pub struct BandLevelWriter(Peaks);

/// Takes the band peaks its [`BandLevelWriter`] put since the last read.
#[derive(Clone, Debug)]
pub struct BandLevelReader(Peaks);

/// Makes a writer for one graphic EQ and the reader of its band peaks.
#[must_use]
pub fn band_levels() -> (BandLevelWriter, BandLevelReader) {
    let peaks = Peaks::default();
    (BandLevelWriter(Arc::clone(&peaks)), BandLevelReader(peaks))
}

impl BandLevelWriter {
    /// Raises the level of each band to its value in `peaks`.
    pub(crate) fn raise(&self, peaks: [f32; BANDS]) {
        for (level, peak) in self.0.iter().zip(peaks) {
            level.fetch_max(peak.to_bits(), Ordering::Relaxed);
        }
    }

    /// Sets the level of each band to its value in `peaks`: an interval
    /// starts there.
    pub(crate) fn replace(&self, peaks: [f32; BANDS]) {
        for (level, peak) in self.0.iter().zip(peaks) {
            level.store(peak.to_bits(), Ordering::Relaxed);
        }
    }
}

impl BandLevelReader {
    /// The largest absolute sample of each band since the last read, in
    /// ascending frequency order. When the EQ rested in between, only the
    /// samples after the rest count. The next read starts from zero.
    #[must_use]
    pub fn take(&self) -> [f32; BANDS] {
        self.0
            .each_ref()
            .map(|level| f32::from_bits(level.swap(0, Ordering::Relaxed)))
    }
}
