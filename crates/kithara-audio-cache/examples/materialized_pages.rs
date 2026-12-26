use std::{num::NonZeroU32, path::Path};

use kithara_assets::{AssetStore, StorageBackend};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioDisk, CacheError, CacheWritePolicy, DiskCodec,
    DiskRetentionPolicy, MaterializationKey, SpillStatus, TrackScope, WriteStatus,
};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_platform::CancelScope;
use kithara_signal::AudioSpec;

#[derive(Pool)]
struct Pools {
    bytes: PoolSlot<u8>,
    graph: PoolSlot<f32>,
}

fn build(
    scope: &CancelScope,
    root: &Path,
) -> Result<AudioCache<Pools>, Box<dyn std::error::Error>> {
    let bytes = PoolConfig::builder().max_buffers(32).build();
    let graph = PoolConfig::builder().max_buffers(8).build();
    let pools = Pools::builder(OverallBudget(1 << 20))
        .bytes(bytes)
        .graph(graph)
        .build()?;
    let disk = AudioDisk::open(
        AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk { root: root.into() })
            .max_bytes(1 << 20)
            .max_assets(8)
            .cancel(scope.token())
            .into_config(),
        DiskRetentionPolicy::QuotaLru,
    )?;
    let config = AudioCacheConfig::new(1_024, 8)
        .with_codec(DiskCodec::graph_f32())
        .with_disk(disk);
    Ok(AudioCache::try_new::<f32>(config, pools, &scope.token())?)
}

fn write_pages(
    cache: &mut AudioCache<Pools>,
    key: &MaterializationKey,
) -> Result<(), Box<dyn std::error::Error>> {
    {
        let pools = cache.pools().clone();
        let mut source = pools.get_with_len::<f32>(16)?;
        for (frame, sample) in source.iter_mut().enumerate() {
            *sample = f32::from(u16::try_from(frame)?);
        }
        cache.reserve_staging(
            source.capacity() * size_of::<f32>(),
            CacheWritePolicy::Playback,
        )?;
        let writer = cache.writer(key, CacheWritePolicy::BackgroundScan)?;
        for index in 0..2 {
            let status = writer.write(cache, index, 8, None, &mut |frame, _| {
                source.get(frame).copied().ok_or(CacheError::Configuration)
            })?;
            if !matches!(status, WriteStatus::Disk(SpillStatus::Stored)) {
                return Err("page did not reach disk".into());
            }
        }
    }
    cache.reserve_staging(0, CacheWritePolicy::Playback)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scope = CancelScope::new(None);
    let root = tempfile::tempdir()?;
    let mut cache = build(&scope, root.path())?;
    let spec = AudioSpec::mono(NonZeroU32::new(48_000).ok_or(CacheError::Configuration)?);
    let key = cache.key(TrackScope::new(1), spec)?;
    write_pages(&mut cache, &key)?;
    if cache.prefetch(&key, [0, 1])? != 2 || !cache.contains_page(&key, 0) {
        return Err("page did not reach RAM".into());
    }
    let audio = cache.pin(&key, 0..2)?;
    let mut output = [0.; 8];
    let read = audio.reader().read_rt(0, 4, &mut output)?;
    if read.frames != output.len()
        || read.miss.is_some()
        || output != [4., 5., 6., 7., 8., 9., 10., 11.]
    {
        return Err("pinned window read failed".into());
    }
    Ok(())
}
