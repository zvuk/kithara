use kithara_assets::LayoutHasher;
use kithara_platform::time::Duration;
use kithara_signal::SegmentId;

use super::{PacketTimeline, Run, Times};
use crate::CacheError::{self, DiskPage};

type Words = [u64; 15];
type Record = [u8; size_of::<Words>()];
type Counts = [u64; 3];
pub(crate) type Descriptor = [u8; 56];
fn conv<T, U: TryFrom<T>>(n: T) -> Result<U, CacheError> {
    U::try_from(n).map_err(|_| DiskPage)
}
impl Run {
    fn encode(&self) -> Result<Record, CacheError> {
        let mut words = Words::default();
        let index = self.segment_index.map_or(0, |i| u64::from(i) + 1);
        let (fields, clocks) = words.split_first_chunk_mut::<7>().ok_or(DiskPage)?;
        *fields = [
            conv(self.start)?,
            self.frame_offset,
            self.lane_frame,
            self.source_revision,
            u64::from(conv::<_, u16>(self.segment.get())?),
            index * 2 + u64::from(self.variant_index.is_some()),
            conv(self.variant_index.unwrap_or_default())?,
        ];
        if let Some(times) = &self.times {
            let pairs = clocks.as_chunks_mut::<2>().0;
            for (fields, time) in pairs.iter_mut().zip(times.iter()) {
                *fields = time.map_or([0, 0], |t| [t.as_secs(), u64::from(t.subsec_nanos()) + 1]);
            }
        }
        let mut record = [0; size_of::<Record>()];
        for (dst, word) in record.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        Ok(record)
    }
    fn decode(record: &Record, remaining: &mut usize) -> Result<Self, CacheError> {
        let mut words = Words::default();
        for (word, bytes) in words.iter_mut().zip(record.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        let mut times = Times::default();
        let (fields, clocks) = words.split_first_chunk::<7>().ok_or(DiskPage)?;
        let [
            st,
            frame_offset,
            lane_frame,
            source_revision,
            seg,
            flags,
            var,
        ] = *fields;
        for (time, &[seconds, nanos]) in times.iter_mut().zip(clocks.as_chunks::<2>().0) {
            let Some(nanos) = nanos.checked_sub(1) else {
                continue;
            };
            if u128::from(nanos) >= Duration::from_secs(1).as_nanos() {
                return Err(DiskPage);
            }
            *time = Some(Duration::new(seconds, conv(nanos)?));
        }
        let timed = times.iter().any(Option::is_some);
        *remaining = remaining.checked_sub(usize::from(timed)).ok_or(DiskPage)?;
        let seg: u16 = conv(seg)?;
        Ok(Self {
            start: conv(st)?,
            frame_offset,
            lane_frame,
            source_revision,
            segment: (0..seg).fold(SegmentId::FIRST, |id, _| id.next()),
            segment_index: (flags / 2).checked_sub(1).map(conv).transpose()?,
            variant_index: (flags % 2 == 1).then(|| conv(var)).transpose()?,
            times: timed.then(|| Box::new(times)),
        })
    }
}
impl PacketTimeline {
    pub(crate) fn descriptor(&self) -> Result<Option<Descriptor>, CacheError> {
        if self.runs.is_empty() {
            return Ok(None);
        }
        let mut header = [0; size_of::<Descriptor>()];
        let mut digest = LayoutHasher::new(b"audio-page-packets-v1");
        let counts = [self.owner, conv(self.runs.len())?, conv(self.timed)?];
        for (dst, n) in header.as_chunks_mut::<8>().0.iter_mut().zip(counts) {
            dst.copy_from_slice(&n.to_le_bytes());
        }
        digest.update_bytes(&header[..size_of::<Counts>()]);
        self.write_records(|bytes| {
            digest.update_bytes(bytes);
            Ok(())
        })?;
        header[size_of::<Counts>()..].copy_from_slice(digest.finish().as_bytes());
        Ok(Some(header))
    }
    pub(crate) fn write_records(
        &self,
        mut write: impl FnMut(&Record) -> Result<(), CacheError>,
    ) -> Result<(), CacheError> {
        for run in &self.runs {
            write(&run.encode()?)?;
        }
        Ok(())
    }
    pub(crate) fn wire_bytes(&self) -> usize {
        self.runs.len() * size_of::<Record>()
    }
}
#[derive(Default)]
pub(crate) struct PacketLayout {
    header: Option<Descriptor>,
    owner: u64,
    count: usize,
    timed: usize,
}
impl PacketLayout {
    pub(crate) fn owner(&self) -> Option<u64> {
        self.header.map(|_| self.owner)
    }
    pub(crate) fn parse(header: Descriptor, frames: usize) -> Result<Self, CacheError> {
        let mut fields = Counts::default();
        for (n, bytes) in fields.iter_mut().zip(header.as_chunks::<8>().0) {
            *n = u64::from_le_bytes(*bytes);
        }
        let [owner, count, timed] = fields;
        let (count, timed): (usize, usize) = (conv(count)?, conv(timed)?);
        if count == 0 || count > frames || timed > count {
            return Err(DiskPage);
        }
        let header = Some(header);
        Ok(Self {
            header,
            owner,
            count,
            timed,
        })
    }
    pub(crate) fn wire_bytes(&self) -> Result<usize, CacheError> {
        self.count.checked_mul(size_of::<Record>()).ok_or(DiskPage)
    }
    pub(crate) fn bytes(&self) -> Result<usize, CacheError> {
        let times = self.timed.checked_mul(size_of::<Times>()).ok_or(DiskPage)?;
        let header = usize::from(self.count != 0) * size_of::<PacketTimeline>();
        self.count
            .checked_mul(size_of::<Run>())
            .and_then(|n| n.checked_add(times))
            .and_then(|n| n.checked_add(header))
            .ok_or(DiskPage)
    }
    pub(crate) fn read(
        self,
        frames: usize,
        mut read: impl FnMut(&mut Record) -> Result<(), CacheError>,
    ) -> Result<PacketTimeline, CacheError> {
        let mut runs = Vec::<Run>::new();
        runs.try_reserve_exact(self.count)
            .map_err(|_| CacheError::Budget)?;
        let mut remaining = self.timed;
        for _ in 0..self.count {
            let mut record = [0; size_of::<Record>()];
            read(&mut record)?;
            runs.push(Run::decode(&record, &mut remaining)?);
        }
        let packets = PacketTimeline {
            owner: self.owner,
            runs,
            timed: self.timed,
        };
        if remaining != 0
            || (self.count != 0 && !packets.covers(frames))
            || !packets.runs.is_sorted_by(|l, r| l.start < r.start)
            || packets.descriptor()? != self.header
        {
            return Err(DiskPage);
        }
        Ok(packets)
    }
}
