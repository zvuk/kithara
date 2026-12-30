use std::num::NonZeroU32;

use kithara_audio::{
    AudioCacheExt, AudioRead, SourceDiscontinuity, TrackScope, mock::TestPcmReader,
};
use kithara_audio_cache::{AudioCache, AudioCacheConfig, CacheError};
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};
use kithara_platform::CancelScope;
use kithara_signal::AudioSpec;

#[derive(Pool)]
struct Pools {
    graph: PoolSlot<f32>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scope = CancelScope::new(None);
    let cfg = PoolConfig::builder().max_buffers(8).build();
    let pools = Pools::builder(OverallBudget(1 << 16)).graph(cfg).build()?;
    let hz = NonZeroU32::new(48_000).ok_or(CacheError::Configuration)?;
    let (spec, ccfg) = (AudioSpec::mono(hz), AudioCacheConfig::new(1_024, 8));
    let cache = AudioCache::try_new::<f32>(ccfg, pools, &scope.token())?;
    let src = TestPcmReader::with_samples(spec, vec![0.5; 16]);
    let mut r = cache.wrap_reader(src, TrackScope::new(1))?;
    r.apply_discontinuity(SourceDiscontinuity::new(0, spec))?;
    let _ = (r.read(&mut [0.; 8])?, r.pin_window(0..1)?);
    let _ = r.read_reverse_planar(8, &mut [&mut [0.; 4]])?;
    let _ = r.open_rt_reader().page(0);
    Ok(())
}
