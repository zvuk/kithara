<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-stream.svg)](https://crates.io/crates/kithara-stream)
[![docs.rs](https://docs.rs/kithara-stream/badge.svg)](https://docs.rs/kithara-stream)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-stream

Bridges async producers (network) to sync consumers (decoders). Exposes:

- the sync `Source` trait that decoders read through;
- the `Stream<T>` wrapper that gives `Source` a `Read + Seek` shape;
- the canonical media vocabulary: `AudioCodec`, `ContainerFormat`, `MediaInfo`, used by every crate that talks about codecs or containers.

## Usage

A consumer opens a `Stream` over a protocol's `StreamType`, such as
`kithara_file::File`, and reads it with `std::io::Read` and `Seek`. Building the
`FileConfig` needs an asset store and a source path, so this half is `no_run`:

```rust,no_run
use std::io::Read;

use kithara_bufpool::HasPool;
use kithara_file::{File, FileConfig};
use kithara_platform::tokio::runtime::Handle;
use kithara_stream::Stream;

fn read_track<S>(runtime: &Handle, config: FileConfig<S>) -> Result<Vec<u8>, Box<dyn std::error::Error>>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let mut stream = runtime.block_on(Stream::<File<S>>::new(config))?;
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    Ok(bytes)
}
```

A protocol crate implements `StreamType` and `Source` instead. This in-memory
source shows the contract a new protocol fills in:

```rust
use std::{io::{Read, Seek, SeekFrom}, num::NonZeroUsize, ops::Range};

use kithara_platform::{sync::{Arc, atomic::{AtomicU64, Ordering}}, time::Duration, tokio::runtime::Builder};
use kithara_stream::{
    Activity, ActivityWriter, ByteMap, PlayheadRead, PlayheadState, PlayheadWrite, ReadOutcome,
    ReaderControl, Source, SourcePhase, SourceProbe, Stream, StreamResult, StreamType, WaitOutcome,
};

struct MemProbe(Vec<u8>, Arc<AtomicU64>);
impl SourceProbe for MemProbe {
    fn byte_map(&self) -> Option<Arc<dyn ByteMap>> { None }
    fn len(&self) -> Option<u64> { Some(self.0.len() as u64) }
    fn phase(&self) -> SourcePhase { SourcePhase::Ready }
    fn phase_at(&self, _r: Range<u64>) -> SourcePhase { SourcePhase::Ready }
    fn position(&self) -> u64 { self.1.load(Ordering::Acquire) }
    fn set_position(&self, p: u64) { self.1.store(p, Ordering::Release); }
}

struct MemSource {
    data: Vec<u8>,
    pos: Arc<AtomicU64>,
    playhead: Arc<PlayheadState>,
    activity: Activity,
    writer: Option<ActivityWriter>,
}
impl Source for MemSource {
    fn playhead_read(&self) -> Arc<dyn PlayheadRead> { Arc::clone(&self.playhead) as Arc<dyn PlayheadRead> }
    fn playhead_write(&self) -> Arc<dyn PlayheadWrite> { Arc::clone(&self.playhead) as Arc<dyn PlayheadWrite> }
    fn activity(&self) -> Activity { self.activity.clone() }
    fn take_activity_writer(&mut self) -> Option<ActivityWriter> { self.writer.take() }
    fn advance(&self, n: u64) { self.pos.fetch_add(n, Ordering::AcqRel); }
    fn len(&self) -> Option<u64> { Some(self.data.len() as u64) }
    fn phase_at(&self, _r: Range<u64>) -> SourcePhase { SourcePhase::Ready }
    fn position(&self) -> u64 { self.pos.load(Ordering::Acquire) }
    fn set_position(&self, p: u64) { self.pos.store(p, Ordering::Release); }
    fn probe(&self) -> Arc<dyn SourceProbe> { Arc::new(MemProbe(self.data.clone(), Arc::clone(&self.pos))) }
    fn wait_range(&mut self, _r: Range<u64>, _t: Option<Duration>, _c: Option<&ReaderControl>) -> StreamResult<WaitOutcome> { Ok(WaitOutcome::Ready) }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> StreamResult<ReadOutcome> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let tail = self.data.get(start..).unwrap_or(&[]);
        let n = tail.len().min(buf.len());
        buf[..n].copy_from_slice(&tail[..n]);
        Ok(NonZeroUsize::new(n).map_or(ReadOutcome::Eof, ReadOutcome::Bytes))
    }
}

struct MemStream;
impl StreamType for MemStream {
    type Config = Vec<u8>;
    type Events = ();
    type Source = MemSource;
    async fn create(data: Vec<u8>) -> Result<MemSource, kithara_stream::SourceError> {
        let writer = ActivityWriter::new();
        let activity = writer.reader();
        Ok(MemSource { data, pos: Arc::new(AtomicU64::new(0)), playhead: Arc::new(PlayheadState::new()), activity, writer: Some(writer) })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = Builder::new_current_thread().enable_all().build()?.block_on(Stream::<MemStream>::new(b"kithara stream bytes".to_vec()))?;
    stream.seek(SeekFrom::Start(8))?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out)?;
    assert_eq!(out, b"stream bytes");
    Ok(())
}
```

## Key Types

- `Source` — sync random-access surface for decoders (`wait_range`, `read_at`, `position`, `len`, `media_info`, `byte_map`, `variant_control`, `abr_handle`).
- `Stream<T>` — `Read + Seek` wrapper around any `T: StreamType`.
- `StreamType` — marker for protocol types (`File`, `Hls`) with associated `Config` and `Events`.
- `AudioCodec` / `ContainerFormat` / `MediaInfo` — canonical media vocabulary, single source of truth.

## Integration

Architectural waist for bytes entering the decoder: protocol crates implement
`StreamType` and `kithara_download::Peer`, while decoder/audio crates consume `Stream<T>`.
`AudioCodec`, `ContainerFormat`, and `MediaInfo` are defined here and re-exported
elsewhere. Download orchestration belongs to `kithara-download`.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-stream) for detailed contracts, invariants, and internals.
