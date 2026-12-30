use std::num::NonZeroU32;

use kithara_audio::{
    Audio, AudioCacheExt, AudioRead, CachedAudioReader, Fetch, ReadOutcome, TrackScope, TrackStep,
    mock::scripted_chunks,
};
use kithara_audio_cache::{AudioCache, AudioCacheConfig, CacheError, MaterializedAudio};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot};
use kithara_platform::CancelScope;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, SourceSpan};

#[derive(Pool)]
struct Pools {
    graph: PoolSlot<f32>,
}

fn scripted_steps(
    pools: &PoolRegion<Pools>,
    spec: AudioSpec,
    span: SourceSpan,
) -> Result<Vec<TrackStep<AudioChunk>>, Box<dyn std::error::Error>> {
    let mut steps = Vec::with_capacity(2);
    for start in [0_u64, 8] {
        let info = AudioChunkInfo {
            spec,
            frames: 8,
            frame_offset: start,
            lane_frame: start,
            timestamp: span.position_at(start).ok_or(CacheError::Configuration)?,
            end_timestamp: span
                .position_at(start + 8)
                .ok_or(CacheError::Configuration)?,
            source_span: span.for_output_range(start..start + 8),
            ..AudioChunkInfo::default()
        };
        if info.source_span.is_none() {
            return Err(CacheError::Configuration.into());
        }
        let mut samples = pools.get_with_len::<f32>(8)?;
        samples.truncate(8);
        let origin = usize::try_from(start)?;
        for (offset, sample) in samples.iter_mut().enumerate() {
            *sample = f32::from(u16::try_from(origin + offset)?);
        }
        steps.push(TrackStep::Produced(Fetch::data(AudioChunk::new(
            info, samples,
        ))));
    }
    Ok(steps)
}

fn open_reader(
    scope: &CancelScope,
) -> Result<CachedAudioReader<Audio<(), AudioChunk>, Pools>, Box<dyn std::error::Error>> {
    let cfg = PoolConfig::builder().max_buffers(8).build();
    let pools = Pools::builder(OverallBudget(1 << 16)).graph(cfg).build()?;
    let hz = NonZeroU32::new(48_000).ok_or(CacheError::Configuration)?;
    let spec = AudioSpec::mono(hz);
    let span = SourceSpan::new(0, 16, hz, 16).ok_or(CacheError::Configuration)?;
    let steps = scripted_steps(&pools, spec, span)?;
    let cache =
        AudioCache::try_new::<f32>(AudioCacheConfig::new(16_384, 8), pools, &scope.token())?;
    let src = scripted_chunks(&scope.token(), spec, steps);
    Ok(cache.wrap_reader(src, TrackScope::new(1))?)
}

fn verify_forward_reads(
    reader: &mut CachedAudioReader<Audio<(), AudioChunk>, Pools>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut first = [0.; 8];
    match reader.read(&mut first)? {
        ReadOutcome::Frames { count, .. }
            if count.get() == 8 && first == [0., 1., 2., 3., 4., 5., 6., 7.] => {}
        _ => return Err("first chunk read mismatch".into()),
    }
    let mut second = [0.; 8];
    match reader.read(&mut second)? {
        ReadOutcome::Frames { count, .. }
            if count.get() == 8 && second == [8., 9., 10., 11., 12., 13., 14., 15.] => {}
        _ => return Err("second chunk read mismatch".into()),
    }
    Ok(())
}

fn verify_pinned_page(
    pinned: &MaterializedAudio,
    index: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let page = pinned
        .reader()
        .page(index)
        .map_err(|_| "pinned page missing")?;
    if page.valid_frames() != 8 {
        return Err("pinned page valid frames".into());
    }
    let channel = page.channel(0)?;
    let origin = index * 8;
    let mut expected = [0.; 8];
    for (offset, slot) in expected.iter_mut().enumerate() {
        *slot = f32::from(u16::try_from(origin + offset)?);
    }
    if channel != expected.as_slice() {
        return Err("pinned page samples".into());
    }
    Ok(())
}

fn verify_pinned_pages(pinned: &MaterializedAudio) -> Result<(), Box<dyn std::error::Error>> {
    for index in 0..2 {
        verify_pinned_page(pinned, index)?;
    }
    let mut output = [0.; 8];
    let read = pinned.reader().read_rt(0, 6, &mut output)?;
    if read.frames != 8 || read.miss.is_some() || output != [6., 7., 8., 9., 10., 11., 12., 13.] {
        return Err("page-boundary read failed".into());
    }
    Ok(())
}

fn verify_reverse_and_miss(
    reader: &mut CachedAudioReader<Audio<(), AudioChunk>, Pools>,
    pinned: &MaterializedAudio,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut reverse = [0.; 16];
    let reversed = [
        15., 14., 13., 12., 11., 10., 9., 8., 7., 6., 5., 4., 3., 2., 1., 0.,
    ];
    if reader.read_reverse_planar(16, &mut [&mut reverse])? != 16 || reverse != reversed {
        return Err("reverse read failed".into());
    }
    let Err(miss) = pinned.reader().page(2) else {
        return Err("page 2 must miss".into());
    };
    if miss.page_index != 2 {
        return Err("page miss index".into());
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scope = CancelScope::new(None);
    let mut reader = open_reader(&scope)?;
    verify_forward_reads(&mut reader)?;
    let pinned = reader.pin_window(0..2)?;
    verify_pinned_pages(&pinned)?;
    verify_reverse_and_miss(&mut reader, &pinned)?;
    let rt = reader.open_rt_reader();
    let page = rt
        .page(0)
        .or_else(|_| rt.page(1))
        .map_err(|_| "internal pin has no resident page")?;
    if page.valid_frames() != 8 {
        return Err("internal page valid frames".into());
    }
    Ok(())
}
