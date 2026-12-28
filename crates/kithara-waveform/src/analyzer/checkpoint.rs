use kithara_blob::{BlobError, Writer};
use kithara_bufpool::{HasPool, PoolRegion};
use rangemap::RangeSet;

use super::{WaveformAnalyzer, waveform::Partial};
use crate::WaveformPartialResume;

fn unique_frames<'a>(
    written: &'a RangeSet<u64>,
    previous: &'a RangeSet<u64>,
) -> impl Iterator<Item = u64> + 'a {
    written.iter().flat_map(|run| previous.gaps(run).flatten())
}

impl Partial {
    pub(super) fn write_packed(
        &self,
        writer: &mut Writer<'_>,
        start: u64,
        previous: Option<&Self>,
    ) {
        let empty = RangeSet::new();
        let shared = previous.map_or(&empty, |held| &held.written);
        let frames = self.samples.as_chunks::<2>().0;
        let unique = || {
            unique_frames(&self.written, shared).map(|at| {
                let offset = usize::try_from(at - start).expect("frame inside window");
                frames[offset]
            })
        };
        let mut count = 0;
        let mut stereo = false;
        for [left, right] in unique() {
            count += 1;
            stereo |= left.to_bits() != right.to_bits();
        }
        writer.write_len(if stereo { count * 2 } else { count });
        for [left, right] in unique() {
            writer.write_f32(left);
            if stereo {
                writer.write_f32(right);
            }
        }
    }
}

impl WaveformPartialResume {
    pub(super) fn restore_window<S: HasPool<f32>>(
        self,
        pass: &WaveformAnalyzer,
        pools: &PoolRegion<S>,
        previous: Option<(&u64, &Partial)>,
    ) -> Result<Partial, BlobError> {
        let len = pass.window_size() * 2;
        if self.samples.iter().any(|sample| !sample.is_finite())
            || (pass.rows.is_none() && self.samples.len() != len)
        {
            return Err(BlobError::Corrupt);
        }
        let mut samples = pools.get_with_len::<f32>(len)?;
        if pass.rows.is_some() {
            self.unpack(&mut samples, pass.hop(), previous)?;
        } else {
            samples.copy_from_slice(&self.samples);
        }
        Ok(Partial {
            samples,
            written: self.written,
            seq: self.seq,
        })
    }

    fn unpack(
        &self,
        target: &mut [f32],
        hop: u64,
        previous: Option<(&u64, &Partial)>,
    ) -> Result<(), BlobError> {
        let start = self.index * hop;
        let frames = target.as_chunks_mut::<2>().0;
        let empty = RangeSet::new();
        let mut shared = &empty;
        if let Some((&index, held)) = previous {
            shared = &held.written;
            let source = held.samples.as_chunks::<2>().0;
            for at in self.written.intersection(shared).flatten() {
                let from = usize::try_from(at - index * hop).map_err(|_| BlobError::Corrupt)?;
                let to = usize::try_from(at - start).map_err(|_| BlobError::Corrupt)?;
                frames[to] = source[from];
            }
        }
        let count = unique_frames(&self.written, shared).count();
        let stereo = self.samples.len() != count;
        if stereo && self.samples.len() != count * 2 {
            return Err(BlobError::Corrupt);
        }
        let channels = if stereo { 2 } else { 1 };
        for (at, pair) in
            unique_frames(&self.written, shared).zip(self.samples.chunks_exact(channels))
        {
            let offset = usize::try_from(at - start).map_err(|_| BlobError::Corrupt)?;
            frames[offset] = [pair[0], pair[channels - 1]];
        }
        Ok(())
    }
}
