use std::num::{NonZeroU32, NonZeroU64, NonZeroU128};

use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_platform::{CancelScope, CancelToken};
use kithara_sample::{Bounded, I24, RatioBound, Sample};
use kithara_signal::{AudioSpec, PlaneStorage, SourceSpan};
use kithara_test_utils::kithara;

use crate::{
    AudioCache, AudioCacheConfig, AudioCacheWriter,
    CacheError::{
        self, Budget, Cancelled, Configuration, Sample as BadSample, UnsupportedPreparation,
    },
    CacheWritePolicy::{BackgroundScan, Playback},
    ConversionLaw as Law,
    ConversionPolicy::{Exact, RoundNearest, Truncate},
    DiskCodec, MaterializationKey, MaterializedAudio, PageKey, PageMiss, ReadOutcome, TrackScope,
    WriteStatus,
};

type F64Key = VecKey<Sample<f64>, 8>;
type I16Key = VecKey<Sample<i16>, 8>;

#[derive(Pool)]
struct Pools {
    bytes: PoolSlot<u8>,
    graph: PoolSlot<f32>,
}

#[derive(Pool)]
struct ConvPools {
    bytes: PoolSlot<u8>,
    f64s: PoolSlot<F64Key>,
    graph: PoolSlot<f32>,
    i16s: PoolSlot<I16Key>,
}

fn cfg_n(n: usize) -> PoolConfig {
    PoolConfig::builder().max_buffers(n).build()
}

fn tok() -> CancelToken {
    CancelScope::new(None).token()
}

fn pools(budget: usize) -> PoolRegion<Pools> {
    let b = Pools::builder(OverallBudget(budget)).bytes(cfg_n(32));
    b.graph(cfg_n(8)).build().expect("pools")
}

fn conv_cache<K>(budget: usize) -> AudioCache<ConvPools, K::Buffer>
where
    K: PageKey<ConvPools>,
    K::Buffer: PlaneStorage + Send + Sync + 'static,
    <K::Buffer as PlaneStorage>::Element: crate::CacheElement,
{
    let b = ConvPools::builder(OverallBudget(budget)).bytes(cfg_n(32));
    let b = b.f64s(cfg_n(8)).graph(cfg_n(8)).i16s(cfg_n(8));
    let reg = b.build().expect("c");
    AudioCache::try_new::<K>(AudioCacheConfig::new(budget, 8), reg, &tok()).expect("c")
}

fn ch0<B: PlaneStorage>(a: &MaterializedAudio<B>, p: usize) -> &[B::Element] {
    a.view(p).expect("page").channel(0).expect("ch0")
}

fn spec() -> AudioSpec {
    AudioSpec::mono(NonZeroU32::new(48_000).expect("rate"))
}

fn geometry(frames: u64) -> SourceSpan {
    SourceSpan::try_from((
        0,
        441,
        NonZeroU128::new(480).expect("ratio"),
        NonZeroU32::new(44_100).expect("rate"),
        frames,
    ))
    .expect("span")
    .with_render_revision(9)
    .with_mapping_revision(NonZeroU64::new(7))
}

fn make_cache(budget: usize) -> AudioCache<Pools> {
    let cfg = AudioCacheConfig::new(budget, 8).with_codec(DiskCodec::graph_f32());
    AudioCache::try_new::<f32>(cfg, pools(budget), &tok()).expect("cache")
}

fn key(cache: &AudioCache<Pools>, src: u64, rev: u64, params: u64) -> MaterializationKey {
    let scope = TrackScope::new(src).with_revision(rev);
    let scope = scope.with_params_hash(params);
    cache.key(scope, spec()).expect("k")
}

fn ramp(frame: usize, _: usize) -> Result<f32, CacheError> {
    let sample = u16::try_from(frame % 65_536).map_err(|_| Configuration)?;
    Ok(f32::from(sample))
}

fn write_ramp(c: &mut AudioCache<Pools>, w: &AudioCacheWriter, i: usize) -> WriteStatus {
    w.write(c, i, 8, None, &mut ramp).expect("ramp")
}

fn write_n(cache: &mut AudioCache<Pools>, writer: &AudioCacheWriter, end: usize) {
    for idx in 0..end {
        write_ramp(cache, writer, idx);
    }
}

fn ram(budget: usize) -> (AudioCache<Pools>, MaterializationKey) {
    let cache = make_cache(budget);
    let key = key(&cache, 1, 0, 0);
    (cache, key)
}

fn eq_err<T, E: PartialEq + std::fmt::Debug>(r: Result<T, E>, e: E) {
    assert_eq!(r.err(), Some(e));
}

#[kithara::test]
fn shared_pages_tail_padding_cross_page_and_partial_miss() {
    let (mut cache, k) = ram(128);
    let a = cache.materialize(&k, 11, &mut ramp).expect("m");
    let other = cache.prepare::<f32>(&k, 0..3, Exact).expect("m");
    assert!(ch0(&a, 0).as_ptr() == ch0(&other, 0).as_ptr());
    assert_eq!(ch0(&a, 1), &[8., 9., 10., 0., 0., 0., 0., 0.]);
    let mut out = [0.; 12];
    let r = other.reader();
    let miss = Some(PageMiss { page_index: 2 });
    let got = r.read_rt(0, 6, &mut out).expect("rt");
    assert_eq!(got, ReadOutcome { frames: 10, miss });
    assert_eq!(&out[..5], &[6., 7., 8., 9., 10.]);
    eq_err(r.read_rt(1, 0, &mut [0.; 2]), Configuration);
    eq_err(r.read_rt(0, usize::MAX, &mut [0.; 2]), Configuration);
}

#[kithara::test]
fn overlapping_pins_budget_refusal_lru_undo_and_prefetch_lru() {
    let (mut cache, k) = ram(64);
    let huge = cache.materialize(&k, usize::MAX, &mut ramp).err();
    let wide = cache.prepare::<f32>(&k, 0..1_000_000, Exact).err();
    assert!(huge == Some(Budget) && wide == Some(Budget));
    let writer = cache.writer(&k, Playback).expect("w");
    write_n(&mut cache, &writer, 2);
    let a = cache.pin(&k, 0..1).expect("a");
    let b = cache.pin(&k, 0..1).expect("b");
    drop(a);
    write_ramp(&mut cache, &writer, 2);
    assert!(cache.pin(&k, 1..2).expect("w").view(1).is_none() && b.view(0).is_some());
    let c = cache.pin(&k, 2..3).expect("c");
    eq_err(writer.write(&mut cache, 3, 8, None, &mut ramp), Budget);
    drop((b, c));
    let mut no_run = |_, _| -> Result<f32, CacheError> { panic!("Undo must reuse PCM") };
    let undo = cache.materialize(&k, 8, &mut no_run).expect("Undo");
    assert!(undo.view(0).is_some() && cache.pools.stats().peak_allocated_bytes <= 64);
    let (mut lru, lk) = ram(96);
    let lw = lru.writer(&lk, Playback).expect("w");
    write_n(&mut lru, &lw, 3);
    let peak = lru.pools.stats().peak_allocated_bytes;
    assert_eq!(lru.prefetch(&lk, [100]).expect("miss"), 0);
    assert!(lru.pools.stats().peak_allocated_bytes == peak && lru.resident_bytes() == 96);
    write_ramp(&mut lru, &lw, 0);
    write_ramp(&mut lru, &lw, 3);
    let win = lru.pin(&lk, 0..3).expect("win");
    assert!(win.view(0).is_some() && win.view(1).is_none() && win.view(2).is_some());
}

#[kithara::test]
fn revision_cancellation_validation_and_generation_retirement() {
    let (mut cache, old) = ram(96);
    let old_w = cache.writer(&old, Playback).expect("w0");
    let mut other = make_cache(96);
    assert_eq!(
        old_w.write(&mut other, 0, 8, None, &mut ramp),
        Err(Configuration)
    );
    let audio = cache.materialize(&old, 8, &mut ramp).expect("g");
    let next = key(&cache, 1, 1, 42);
    let writer = cache.writer(&next, Playback).expect("w");
    assert!(old_w.cancel_token().is_cancelled());
    let short = SourceSpan::new(0, 7, spec().sample_rate, 7).expect("short span");
    eq_err(
        writer.write(&mut cache, 0, 8, Some(short), &mut ramp),
        Configuration,
    );
    eq_err(old_w.write(&mut cache, 1, 8, None, &mut ramp), Cancelled);
    eq_err(
        writer.write(&mut cache, 0, 8, None, &mut |_, _| Ok(f32::NAN)),
        BadSample,
    );
    assert!(cache.pin(&next, 0..1).expect("w").view(0).is_none());
    write_ramp(&mut cache, &writer, 0);
    cache.evict_source(1);
    assert!(cache.resident_bytes() == 32 && cache.pin(&old, 0..1).expect("w").view(0).is_none());
    assert_eq!(ch0(&audio, 0)[7], 7.);
    drop(audio);
    cache.collect();
    assert_eq!(cache.resident_bytes(), 0);
    let (mut cc, ck) = ram(64);
    let cw = cc.writer(&ck, Playback).expect("cw");
    let tok = cw.cancel_token().clone();
    let mid = cw.write(&mut cc, 0, 8, None, &mut |f, _| {
        if f == 4 {
            tok.cancel();
        }
        ramp(f, 0)
    });
    assert!(mid == Err(Cancelled) && cc.resident_bytes() == 0);
    let next_cw = cc.writer(&key(&cc, 1, 1, 0), Playback).expect("next");
    drop(cc);
    assert!(next_cw.cancel_token().is_cancelled());
}

#[kithara::test]
fn playback_updates_mapping_while_scan_preserves_playback() {
    let (mut cache, k) = ram(128);
    let scan = cache.writer(&k, BackgroundScan).expect("scan");
    let playback = cache.writer(&k, Playback).expect("playback");
    let prior = geometry(8);
    let next = prior.with_render_revision(10);
    scan.write(&mut cache, 0, 8, Some(prior), &mut ramp)
        .expect("initial");
    playback
        .write(&mut cache, 0, 8, Some(next), &mut |_, _| Ok(0.5))
        .expect("replace");
    scan.write(&mut cache, 0, 8, Some(prior), &mut ramp)
        .expect("rescan");
    let audio = cache.pin(&k, 0..1).expect("pin");
    assert_eq!(audio.view(0).expect("page").source_span(), Some(next));
    assert_eq!(ch0(&audio, 0), &[0.5; 8]);
}

#[kithara::test]
fn ram_scan_resistance_and_wire_descriptor_isolation() {
    type Unit = Sample<f32, Bounded<RatioBound<1>>>;
    let mut cache = make_cache(15 * 1024 * 1024);
    cache.config.page_frames = 4096;
    let hot = key(&cache, 1, 0, 0);
    let audio = cache.materialize(&hot, 8, &mut ramp).expect("h");
    let sk = key(&cache, 2, 0, 0);
    let scan = cache.writer(&sk, BackgroundScan).expect("s");
    write_n(&mut cache, &scan, 100);
    assert!(audio.view(0).is_some());
    let pb = cache.writer(&hot, Playback).expect("pb");
    for idx in 1..1000 {
        write_ramp(&mut cache, &pb, idx);
    }
    assert!(cache.pools.stats().peak_allocated_bytes <= 15 * 1024 * 1024);
    let (mut unp, uk) = ram(64);
    let uw = unp.writer(&uk, Playback).expect("uw");
    write_n(&mut unp, &uw, 2);
    let sw = unp.writer(&key(&unp, 2, 0, 0), BackgroundScan).expect("sw");
    for idx in 0..200 {
        assert_eq!(write_ramp(&mut unp, &sw, idx), WriteStatus::Skipped);
    }
    let hw = unp.pin(&uk, 0..2).expect("hw");
    assert!(hw.view(0).is_some() && hw.view(1).is_some());
    let unit = DiskCodec::<Unit>::pcm().expect("unit");
    let wide = DiskCodec::<Sample<f32>>::pcm().expect("wide");
    assert_ne!(unit.descriptor, wide.descriptor);
    let mut bytes = [0; 4];
    (wide.encode)(Sample::new(2.).expect("fin"), &mut bytes);
    assert_eq!((unit.decode)(&bytes).err(), Some(BadSample));
    let i24c = DiskCodec::<Sample<I24>>::pcm().expect("I24");
    assert!(i24c.width == 3 && size_of::<Sample<I24>>() == 4);
    let mut geom = make_cache(128);
    geom.config.page_frames = 16;
    let mono = key(&unp, 1, 0, 0);
    assert_ne!(mono, key(&geom, 1, 0, 0));
    let stereo = unp.key(TrackScope::new(1), AudioSpec::stereo(spec().sample_rate));
    assert_ne!(mono, stereo.expect("st"));
}

#[kithara::test]
fn recycled_capacity_limits_native_and_converted_pages() {
    let mut typed = conv_cache::<I16Key>(16_384);
    let mut large = typed.pools.get::<I16Key>();
    large.try_reserve(4096).expect("pw");
    let bytes = large.capacity() * size_of::<Sample<i16>>();
    drop(large);
    typed.config.ram_bytes = 64;
    let key = typed.key(TrackScope::new(1), spec()).expect("k");
    let mut sample = |_, _| Ok(Sample::<i16>::new(1).expect("s"));
    eq_err(typed.materialize(&key, 8, &mut sample), Budget);
    typed.config.ram_bytes = bytes;
    let audio = typed.materialize(&key, 8, &mut sample).expect("a");
    typed.evict_source(1);
    assert_eq!(typed.resident_bytes(), bytes);
    drop(audio);
    typed.collect();
    assert_eq!(typed.resident_bytes(), 0);
    let mut graph = conv_cache::<f32>(16_384);
    let mut large = graph.pools.get::<I16Key>();
    large.try_reserve(4096).expect("pw");
    drop(large);
    graph.config.ram_bytes = 64;
    let key = graph.key(TrackScope::new(1), spec()).expect("k");
    let _audio = graph.materialize(&key, 8, &mut ramp).expect("g");
    eq_err(graph.prepare::<I16Key>(&key, 0..1, RoundNearest), Budget);
    assert_eq!(graph.resident_bytes(), 32);
    drop(graph.pools.get_with_len::<f32>(1024).expect("f32"));
    let k2 = graph.key(TrackScope::new(2), spec()).expect("k2");
    eq_err(graph.materialize(&k2, 8, &mut ramp), Budget);
}

#[kithara::test]
fn mixed_format_preparation_reuse_provenance_and_budget() {
    let mut ic = conv_cache::<I16Key>(256);
    let ik = ic.key(TrackScope::new(1), spec()).expect("k");
    let s16 = Sample::<i16>::new(-16384).expect("i16");
    let span = geometry(8);
    let writer = ic.writer(&ik, Playback).expect("writer");
    writer
        .write(&mut ic, 0, 8, Some(span), &mut |_, _| Ok(s16))
        .expect("p");
    let audio = ic.pin(&ik, 0..1).expect("pin");
    let id = ic.prepare::<I16Key>(&ik, 0..1, Exact).expect("i");
    assert!(id.provenance().law() == Law::Identity && !id.provenance().precision_loss());
    assert_eq!(ch0(&audio, 0).as_ptr(), ch0(&id, 0).as_ptr());
    let deck = ic.prepare::<f32>(&ik, 0..2, Exact).expect("d");
    let samp = ic.prepare::<f32>(&ik, 0..2, Exact).expect("s");
    let m = deck.reader().page(1).unwrap_err();
    assert_eq!(m, PageMiss { page_index: 1 });
    assert!(deck.provenance().law() == Law::Exact && !deck.provenance().precision_loss());
    assert!(ch0(&deck, 0)[0] == -0.5_f32 && ch0(&deck, 0).as_ptr() == ch0(&samp, 0).as_ptr());
    assert_eq!(id.view(0).expect("native").source_span(), Some(span));
    assert_eq!(deck.view(0).expect("converted").source_span(), Some(span));
    ic.pages.clear();
    let reused = ic
        .prepare::<f32>(&ik, 0..1, Exact)
        .expect("reuse after native eviction");
    assert_eq!(reused.view(0).expect("reused").source_span(), Some(span));
    let wide = Sample::<f64>::new(0.25).expect("f64");
    let mut ft = conv_cache::<F64Key>(64);
    let fk = ft.key(TrackScope::new(1), spec()).expect("k");
    let _src = ft.materialize(&fk, 8, &mut |_, _| Ok(wide)).expect("s");
    for (policy, err) in [
        (Exact, UnsupportedPreparation),
        (Truncate, UnsupportedPreparation),
        (RoundNearest, Budget),
    ] {
        eq_err(ft.prepare::<f32>(&fk, 0..1, policy), err);
    }
    assert_eq!(ft.resident_bytes(), 64);
    assert!(ft.pin(&fk, 0..1).expect("s").view(0).is_some());
    let mut fo = conv_cache::<F64Key>(128);
    let fk2 = fo.key(TrackScope::new(1), spec()).expect("k");
    let _s2 = fo.materialize(&fk2, 8, &mut |_, _| Ok(wide)).expect("s2");
    let nar = fo.prepare::<f32>(&fk2, 0..1, RoundNearest).expect("ok");
    assert!(nar.provenance().law() == Law::RoundNearest && nar.provenance().precision_loss());
    let mut gr = conv_cache::<f32>(256);
    let gk = gr.key(TrackScope::new(1), spec()).expect("k");
    let half = gr.materialize(&gk, 8, &mut |_, _| Ok(0.5 / 32768.0_f32));
    let _g = half.expect("g");
    let rn = gr.prepare::<I16Key>(&gk, 0..1, RoundNearest).expect("rn");
    let tr = gr.prepare::<I16Key>(&gk, 0..1, Truncate).expect("tr");
    assert!(rn.provenance().law() == Law::RoundNearest && rn.provenance().precision_loss());
    assert!(tr.provenance().law() == Law::Truncate && tr.provenance().precision_loss());
    assert!(ch0(&rn, 0)[0].get() == 1 && ch0(&tr, 0)[0].get() == 0);
}

#[kithara::test]
fn ram_only_cache_runs_on_graph_pool_inside_larger_region() {
    #[derive(Pool)]
    struct GraphOnly {
        graph: PoolSlot<f32>,
    }
    let graph = PoolConfig::builder().max_buffers(8).build();
    let b = GraphOnly::builder(OverallBudget(1024));
    let pools = b.graph(graph).build().expect("pools");
    let made = AudioCache::try_new::<f32>(AudioCacheConfig::new(128, 8), pools, &tok());
    let mut cache = made.expect("cache");
    let k = cache.key(TrackScope::new(1), spec()).expect("k");
    let audio = cache.materialize(&k, 8, &mut ramp).expect("p");
    assert!(audio.view(0).is_some() && cache.ram_bytes() == 128);
    cache.reserve_staging(96, Playback).expect("s");
    assert_eq!(cache.resident_bytes(), 128);
    eq_err(cache.reserve_staging(97, Playback), Budget);
    assert_eq!(cache.resident_bytes(), 128);
    cache.reserve_staging(0, Playback).expect("rel");
    assert_eq!(cache.resident_bytes(), 32);
}

#[kithara::test]
fn private_packet_conversions_reject_foreign_sessions_and_preserve_borrows() {
    let mut cache = conv_cache::<f32>(1024 * 1024);
    let k = cache.key(TrackScope::new(1), spec()).expect("key");
    let w = cache.writer(&k, Playback).expect("writer");
    cache.begin_packets(&w, crate::ScanReuse::Verified).unwrap();
    let info = kithara_signal::AudioChunkInfo {
        spec: spec(),
        frames: 8,
        ..Default::default()
    };
    cache.stage_packet(&w, 0, info).expect("stage");
    let res = w.write_packets(&mut cache, 0, geometry(8), &mut ramp);
    assert_eq!(res, Ok(WriteStatus::Resident));
    let held = cache.prepare::<F64Key>(&k, 0..1, Exact).expect("own");
    assert_eq!(ch0(&held, 0)[7].get(), 7.);
    let miss = |c: &mut AudioCache<_, _>| {
        let conv = c.prepare::<F64Key>(&k, 0..1, Exact).unwrap();
        c.pin(&k, 0..1).unwrap().view(0).is_none() && conv.view(0).is_none()
    };
    cache.finish_packets();
    assert!(miss(&mut cache));
    cache.begin_packets(&w, crate::ScanReuse::Verified).unwrap();
    assert!(miss(&mut cache));
    cache.stage_packet(&w, 0, info).expect("stage2");
    let wrote2 = w.write_packets(&mut cache, 0, geometry(8), &mut |f, _| ramp(f + 100, 0));
    assert_eq!(wrote2, Ok(WriteStatus::Resident));
    let next = cache.prepare::<F64Key>(&k, 0..1, Exact).expect("next");
    assert_eq!((ch0(&next, 0)[7].get(), ch0(&held, 0)[7].get()), (107., 7.));
    let bytes = cache.resident_bytes();
    drop(held);
    cache.collect();
    assert!(cache.resident_bytes() < bytes && ch0(&next, 0)[7].get() == 107.);
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::path::{Path, PathBuf};

    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolRegion, PoolSlot, PooledVec, VecKey};
    use kithara_platform::CancelToken;
    use kithara_sample::{I24, Sample, U24};
    use kithara_test_utils::kithara;

    use super::{
        F64Key, Pools, cfg_n, ch0, conv_cache, eq_err, geometry, key, make_cache, ramp, spec, tok,
        write_n, write_ramp,
    };
    use crate::{
        AudioCache, AudioCacheConfig, AudioCacheWriter, AudioDisk, CacheElement,
        CacheError::{Budget, DiskPage},
        CacheWritePolicy::{BackgroundScan, Playback},
        ConversionPolicy::Exact,
        DiskCodec,
        DiskRetentionPolicy::{self, Ephemeral, QuotaLru},
        MaterializationKey, PageKey, SpillStatus, TrackScope, WirePolicy, WireRepr, WriteStatus,
    };

    const STORED: WriteStatus = WriteStatus::Disk(SpillStatus::Stored);
    const UNAVAILABLE: WriteStatus = WriteStatus::Disk(SpillStatus::Unavailable);

    fn disk_store<S: HasPool<u8> + Send + Sync + 'static>(
        root: &Path,
        pools: PoolRegion<S>,
        max_bytes: u64,
        max_assets: usize,
        retention: DiskRetentionPolicy,
        cancel: CancelToken,
    ) -> AudioDisk<S> {
        let b = AssetStore::builder(pools).backend(StorageBackend::Disk { root: root.into() });
        let b = b.max_bytes(max_bytes);
        let b = b.max_assets(max_assets).cancel(cancel);
        AudioDisk::open(b.into_config(), retention).expect("d")
    }

    fn run_typed<S, T>(pools: PoolRegion<S>, raw: T::Raw)
    where
        S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>> + Send + Sync + 'static,
        T: WireRepr,
        Sample<T>: CacheElement + crate::SamplePrepare<Sample<T>>,
        T::DefaultPolicy: WirePolicy<T>,
        VecKey<Sample<T>, 8>: PageKey<S, Buffer = PooledVec<Sample<T>, 8>>,
    {
        let codec = DiskCodec::<Sample<T>>::pcm().expect("codec");
        let cfg = AudioCacheConfig::<Sample<T>>::new(65536, 8).with_codec(codec);
        let made = AudioCache::try_new::<VecKey<Sample<T>, 8>>(cfg, pools.clone(), &tok());
        let mut cache: AudioCache<_, PooledVec<Sample<T>, 8>> = made.expect("cache");
        let k = cache.key(TrackScope::new(1), spec()).expect("k");
        let val = Sample::<T>::new(raw).expect("val");
        let audio = cache.materialize(&k, 3, &mut |_, _| Ok(val)).expect("p");
        let prep = cache.prepare::<VecKey<Sample<T>, 8>>(&k, 0..1, Exact);
        let second = prep.expect("i");
        let a = ch0(&audio, 0);
        assert_eq!(a.as_ptr(), ch0(&second, 0).as_ptr());
        let eq = Sample::<T>::silence().expect("eq").get();
        assert_eq!(format!("{:?}", a[0].get()), format!("{:?}", raw));
        assert_eq!(format!("{:?}", a[3].get()), format!("{:?}", eq));
        assert!(pools.stats().allocated_bytes >= 8 * size_of::<Sample<T>>());
        let root = tempfile::tempdir().expect("dir");
        let disk = disk_store(root.path(), pools, 65536, 8, QuotaLru, tok());
        cache.config.disk = Some(Box::new(disk));
        let scan = cache.writer(&k, BackgroundScan).expect("s");
        let wrote = scan.write(&mut cache, 1, 3, None, &mut |_, _| Ok(val));
        assert_eq!(wrote.expect("w"), STORED);
        assert_eq!(cache.prefetch(&k, [1]).expect("pf"), 1);
        assert_eq!(cache.valid_frames(&k, 1), Some(3));
        let reloaded = cache.pin(&k, 1..2).expect("pin");
        let v = DiskCodec::<Sample<T>>::pcm().expect("v");
        for (orig, loaded) in a.iter().zip(ch0(&reloaded, 1)) {
            let (mut b0, mut b1) = ([0; 8], [0; 8]);
            (v.encode)(*orig, &mut b0[..v.width]);
            (v.encode)(*loaded, &mut b1[..v.width]);
            assert_eq!(b0, b1);
        }
    }

    macro_rules! check_pcm {
        ($ty:ty, $val:expr) => {{
            #[derive(Pool)]
            struct Typed {
                bytes: PoolSlot<u8>,
                pcm: PoolSlot<VecKey<Sample<$ty>, 8>>,
            }
            let b = Typed::builder(OverallBudget(65536)).bytes(cfg_n(32));
            run_typed::<Typed, $ty>(b.pcm(cfg_n(8)).build().expect("p"), $val);
        }};
    }

    fn overwrite_disk_page<F: FnOnce(&mut Vec<u8>)>(
        root: &Path,
        k: &MaterializationKey,
        i: usize,
        f: F,
    ) {
        let path = page_file(root, k, &format!("v1-{i:06}.raw"));
        let mut bytes = std::fs::read(&path).expect("read");
        f(&mut bytes);
        std::fs::write(&path, bytes).expect("write");
    }

    fn seed(cache: &mut AudioCache<Pools>, k: &MaterializationKey) {
        let w = cache.writer(k, BackgroundScan).expect("s");
        assert_eq!(write_ramp(cache, &w, 0), STORED);
    }

    fn root_path(root: &Path, k: &MaterializationKey) -> PathBuf {
        let (sid, rev, ph) = (k.source_id(), k.revision(), k.params_hash());
        let sh = k.spec_hash();
        let dir = format!("s{sid:016x}-{rev}-{ph}-{sh}");
        root.join("audio-pages-v2").join(dir)
    }

    fn page_file(root: &Path, k: &MaterializationKey, name: &str) -> PathBuf {
        root_path(root, k).join("audio-pages").join(name)
    }

    fn open_disk(root: &Path, quota: u64, retention: DiskRetentionPolicy) -> AudioCache<Pools> {
        let mut cache = make_cache(1024 * 1024);
        let disk = disk_store(root, cache.pools().clone(), quota, 8, retention, tok());
        cache.config.disk = Some(Box::new(disk));
        cache
    }

    fn single_root_cache(
        root: &Path,
        retention: DiskRetentionPolicy,
        cancel: CancelToken,
    ) -> AudioCache<Pools> {
        let mut cache = make_cache(1024 * 1024);
        let disk = disk_store(root, cache.pools().clone(), 4096, 1, retention, cancel);
        cache.config.disk = Some(Box::new(disk));
        cache
    }

    fn boot(quota: u64, retention: DiskRetentionPolicy) -> (tempfile::TempDir, AudioCache<Pools>) {
        let root = tempfile::tempdir().expect("dir");
        let cache = open_disk(root.path(), quota, retention);
        (root, cache)
    }

    type BootK = (tempfile::TempDir, AudioCache<Pools>, MaterializationKey);

    fn bootk(quota: u64, retention: DiskRetentionPolicy) -> BootK {
        let (root, cache) = boot(quota, retention);
        let key = key(&cache, 1, 0, 0);
        (root, cache, key)
    }

    fn scan_writer(cache: &mut AudioCache<Pools>, k: &MaterializationKey) -> AudioCacheWriter {
        cache.writer(k, BackgroundScan).expect("w")
    }

    #[kithara::test]
    fn all_twelve_pcm_formats_share_pages_charge_capacity_and_roundtrip_disk() {
        check_pcm!(f32, -0.0_f32);
        check_pcm!(f64, 0.123456789012345_f64);
        check_pcm!(i8, -127_i8);
        check_pcm!(u8, 255_u8);
        check_pcm!(i16, -1234_i16);
        check_pcm!(u16, 65535_u16);
        check_pcm!(I24, -8388607_i32);
        check_pcm!(U24, 16777215_u32);
        check_pcm!(i32, -1234567_i32);
        check_pcm!(u32, 1234567_u32);
        check_pcm!(i64, i64::MAX);
        check_pcm!(u64, u64::MAX);
    }

    #[kithara::test]
    fn disk_scan_prefetch_corruption_and_ephemeral_retirement() {
        let (root, mut cache, k) = bootk(1024 * 1024, Ephemeral);
        let writer = scan_writer(&mut cache, &k);
        for idx in 0..100 {
            assert_eq!(write_ramp(&mut cache, &writer, idx), STORED);
        }
        let peak = cache.pools.stats().peak_allocated_bytes;
        assert!(cache.resident_bytes() == 0 && peak < 64 * 1024);
        assert_eq!(cache.prefetch(&k, (0..2).rev()), Ok(2));
        let audio = cache.pin(&k, 0..2).expect("d");
        let sampler = cache.pin(&k, 0..2).expect("s");
        let mut out = [0.; 8];
        let frames = audio.reader().read_rt(0, 4, &mut out).expect("rt").frames;
        assert_eq!(frames, 8);
        assert_eq!(out, [4., 5., 6., 7., 8., 9., 10., 11.]);
        overwrite_disk_page(root.path(), &k, 2, |bytes| bytes[0] ^= 1);
        eq_err(cache.prefetch(&k, [2]), DiskPage);
        assert_eq!(write_ramp(&mut cache, &writer, 2), STORED);
        overwrite_disk_page(root.path(), &k, 2, |bytes| *bytes = b"torn".to_vec());
        eq_err(cache.prefetch(&k, [2]), DiskPage);
        assert_eq!(write_ramp(&mut cache, &writer, 2), STORED);
        assert_eq!(cache.prefetch(&k, [2]), Ok(1));
        let path = root_path(root.path(), &k);
        drop((writer, audio));
        assert!(path.exists());
        drop(sampler);
        assert!(!path.exists());
    }

    #[kithara::test]
    fn disk_external_truncation_and_deletion_recovery() {
        let (root, mut cache, k) = bootk(1024 * 1024, QuotaLru);
        let w = scan_writer(&mut cache, &k);
        assert!(write_ramp(&mut cache, &w, 0) == STORED && write_ramp(&mut cache, &w, 1) == STORED);
        std::fs::write(page_file(root.path(), &k, "v1-000000.raw"), b"torn").expect("trunc");
        std::fs::remove_file(page_file(root.path(), &k, "v1-000001.raw")).expect("rm");
        let e0 = cache.prefetch(&k, [0]);
        let e1 = cache.prefetch(&k, [1]);
        assert!(e0 == Err(DiskPage) && e1 == Err(DiskPage));
        assert!(write_ramp(&mut cache, &w, 0) == STORED && write_ramp(&mut cache, &w, 1) == STORED);
        assert_eq!(cache.prefetch(&k, [0, 1]), Ok(2));
        drop((w, cache));
        let (r2, mut c2, k2) = bootk(216, QuotaLru);
        let w2 = scan_writer(&mut c2, &k2);
        assert!(write_ramp(&mut c2, &w2, 0) == STORED && write_ramp(&mut c2, &w2, 1) == STORED);
        drop((w2, c2));
        std::fs::write(page_file(r2.path(), &k2, "v1-000000.raw"), b"torn").expect("trunc");
        std::fs::remove_file(page_file(r2.path(), &k2, "v1-000001.raw")).expect("rm");
        let mut c2 = open_disk(r2.path(), 216, QuotaLru);
        let k2 = key(&c2, 1, 0, 0);
        assert_eq!(c2.prefetch(&k2, [0, 1]), Ok(0));
        let w2 = scan_writer(&mut c2, &k2);
        assert!(write_ramp(&mut c2, &w2, 0) == STORED && write_ramp(&mut c2, &w2, 1) == STORED);
        assert_eq!(c2.prefetch(&k2, [0, 1]), Ok(2));
    }

    #[kithara::test]
    fn disk_quota_lru_recency_reopen_and_unavailable_degradation() {
        let (root, mut cache, cold) = bootk(600, QuotaLru);
        let w = scan_writer(&mut cache, &cold);
        for idx in 0..4 {
            assert_eq!(write_ramp(&mut cache, &w, idx), STORED);
        }
        drop(w);
        let cold_path = root_path(root.path(), &cold);
        assert!(cold_path.exists());
        let active = key(&cache, 2, 0, 0);
        let writer = scan_writer(&mut cache, &active);
        write_n(&mut cache, &writer, 4);
        assert!(!cold_path.exists() && cache.prefetch(&active, [0]) == Ok(1));
        let reused = cache.writer(&cold, BackgroundScan).expect("re");
        assert!(write_ramp(&mut cache, &reused, 0) == STORED);
        assert!(write_ramp(&mut cache, &reused, 1) == UNAVAILABLE);
        drop(reused);
        assert_eq!(cache.prefetch(&cold, [0]), Ok(1));
        let audio = cache.pin(&active, 0..1).expect("pin");
        cache.evict_source(2);
        assert!(audio.view(0).is_some());
        drop((writer, audio));
        cache.collect();
        assert_eq!(cache.prefetch(&active, [0]), Ok(0));
        let (r2, mut ro) = boot(4096, QuotaLru);
        let keys = [key(&ro, 7, 0, 0), key(&ro, 7, 1, 1), key(&ro, 8, 0, 0)];
        for k in &keys {
            seed(&mut ro, k);
        }
        drop(ro);
        let mut ro = open_disk(r2.path(), 4096, QuotaLru);
        ro.evict_source(7);
        assert!(ro.prefetch(&keys[0], [0]) == Ok(0) && ro.prefetch(&keys[1], [0]) == Ok(0));
        assert_eq!(ro.prefetch(&keys[2], [0]), Ok(1));
        let (r3, mut rec) = boot(216, QuotaLru);
        let (a, b, c) = (key(&rec, 1, 0, 0), key(&rec, 2, 0, 0), key(&rec, 3, 0, 0));
        seed(&mut rec, &a);
        seed(&mut rec, &b);
        assert_eq!(rec.prefetch(&a, [0]), Ok(1));
        rec.pages.clear();
        seed(&mut rec, &c);
        assert!(rec.prefetch(&a, [0]) == Ok(1) && rec.prefetch(&b, [0]) == Ok(0));
        let d = r3.path().join("audio-pages-v2");
        std::fs::remove_dir_all(&d).expect("r");
        std::fs::write(&d, b"blocked").expect("blk");
        let ram_only = rec.materialize(&a, 8, &mut ramp).expect("ram");
        assert!(ram_only.view(0).is_some());
        drop(ram_only);
        rec.evict_one().expect("evict");
        assert_eq!(rec.last_spill_status(), SpillStatus::Unavailable);
        let scan = scan_writer(&mut rec, &a);
        assert_eq!(write_ramp(&mut rec, &scan, 1), UNAVAILABLE);
    }

    #[kithara::test]
    fn corrupt_prefetch_and_full_window_reverse_prefetch_protect_playback() {
        let (root, mut cache) = boot(4 * 1024 * 1024, QuotaLru);
        cache.config.page_frames = 8192;
        let hot = key(&cache, 1, 0, 0);
        let writer = cache.writer(&hot, Playback).expect("pb");
        write_n(&mut cache, &writer, 29);
        let bad = key(&cache, 2, 0, 0);
        let scan = scan_writer(&mut cache, &bad);
        assert_eq!(write_ramp(&mut cache, &scan, 0), STORED);
        overwrite_disk_page(root.path(), &bad, 0, |bytes| *bytes = b"torn".to_vec());
        let before = cache.resident_bytes();
        assert!(cache.prefetch(&bad, [0]) == Err(DiskPage) && cache.resident_bytes() == before);
        let pinned = cache.pin(&hot, 0..29).expect("h");
        assert!((0..29).all(|idx| pinned.view(idx).is_some()));
        drop(pinned);
        let rev_scan = scan_writer(&mut cache, &hot);
        for idx in 29..32 {
            write_ramp(&mut cache, &rev_scan, idx);
        }
        let mut pressure = cache.pools.get::<u8>();
        let stats = cache.pools.stats();
        let fill = pressure.capacity() + stats.max_bytes - stats.allocated_bytes;
        pressure.ensure_len(fill).expect("fill");
        assert_eq!(cache.prefetch(&hot, (29..32).rev()), Ok(3));
        let (r2, mut tight, tk) = bootk(108, QuotaLru);
        let play = tight.materialize(&tk, 8, &mut ramp).expect("pb");
        let tscan = scan_writer(&mut tight, &tk);
        assert!(write_ramp(&mut tight, &tscan, 1) == STORED);
        assert!(write_ramp(&mut tight, &tscan, 2) == UNAVAILABLE);
        assert!(play.view(0).is_some() && tight.prefetch(&tk, [2]) == Ok(0));
        overwrite_disk_page(r2.path(), &tk, 1, |bytes| bytes[0] ^= 1);
        eq_err(tight.prefetch(&tk, [1]), DiskPage);
        assert_eq!(write_ramp(&mut tight, &tscan, 1), STORED);
        assert_eq!(tight.prefetch(&tk, [1]), Ok(1));
    }

    #[kithara::test]
    fn replacement_keeps_prior_samples_on_budget_and_late_pcm_failure() {
        let (root, mut cache, k) = bootk(216, QuotaLru);
        let writer = scan_writer(&mut cache, &k);
        for idx in 1..=2 {
            assert_eq!(write_ramp(&mut cache, &writer, idx), STORED);
        }
        let mut held = cache.materialize(&k, 8, &mut ramp).expect("pin");
        let samples = ch0(&held, 0).to_vec();
        cache.config.ram_bytes = cache.resident_bytes();
        eq_err(cache.prefetch_replacing(&k, [1], Some(&mut held)), Budget);
        assert_eq!(ch0(&held, 0), samples);
        cache.config.ram_bytes = 1024;
        overwrite_disk_page(root.path(), &k, 2, |bytes| {
            bytes
                .last_chunk_mut::<4>()
                .expect("PCM")
                .copy_from_slice(&f32::NAN.to_le_bytes());
        });
        eq_err(
            cache.prefetch_replacing(&k, [1, 2], Some(&mut held)),
            DiskPage,
        );
        assert_eq!(ch0(&held, 0), samples);
        assert!(cache.contains_page(&k, 1));
        assert!(!cache.contains_page(&k, 2));
        assert_eq!(write_ramp(&mut cache, &writer, 2), STORED);
        assert_eq!(cache.prefetch_replacing(&k, [2], Some(&mut held)), Ok(1));
        assert!(held.view(0).is_none());
    }

    #[kithara::test]
    fn playback_replaces_equal_size_scan_geometry() {
        let (root, mut cache, k) = bootk(300, QuotaLru);
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(
            scan.write(&mut cache, 0, 3, Some(geometry(3)), &mut ramp),
            Ok(STORED)
        );
        let path = page_file(root.path(), &k, "v1-000000.raw");
        assert_eq!(path.metadata().expect("scan").len(), 300);
        let playback = cache.writer(&k, Playback).expect("playback");
        let span = geometry(8);
        assert_eq!(
            playback.write(&mut cache, 0, 8, Some(span), &mut ramp),
            Ok(WriteStatus::Resident)
        );
        cache.evict_one().expect("spill");
        assert_eq!(cache.last_spill_status(), SpillStatus::Stored);
        assert_eq!(path.metadata().expect("playback").len(), 300);
        drop((playback, scan, cache));
        let mut reopened = open_disk(root.path(), 300, QuotaLru);
        assert_eq!(reopened.prefetch(&k, [0]), Ok(1));
        let audio = reopened.pin(&k, 0..1).expect("pin");
        let page = audio.view(0).expect("page");
        assert_eq!(page.valid_frames(), 8);
        assert_eq!(page.source_span(), Some(span));
        assert_eq!(ch0(&audio, 0), &[0., 1., 2., 3., 4., 5., 6., 7.]);
    }

    #[kithara::test]
    fn playback_replaces_prefetched_scan_without_changing_pins() {
        let (_root, mut cache, k) = bootk(300, QuotaLru);
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(
            scan.write(&mut cache, 0, 3, Some(geometry(3)), &mut ramp),
            Ok(STORED)
        );
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let old = cache.pin(&k, 0..1).expect("scan pin");
        let bytes = cache.resident_bytes();
        let playback = cache.writer(&k, Playback).expect("playback");
        assert_eq!(
            playback.write(&mut cache, 0, 8, Some(geometry(8)), &mut ramp),
            Ok(WriteStatus::Resident)
        );
        assert_eq!(cache.resident_bytes(), 2 * bytes);
        cache.evict_one().expect("spill");
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let new = cache.pin(&k, 0..1).expect("playback pin");
        assert_eq!(new.view(0).expect("page").source_span(), Some(geometry(8)));
        assert_eq!(ch0(&new, 0), &[0., 1., 2., 3., 4., 5., 6., 7.]);
        assert_eq!(old.view(0).expect("page").source_span(), Some(geometry(3)));
        assert_eq!(ch0(&old, 0)[7], 0.);
        drop(old);
        cache.collect();
        assert_eq!(cache.resident_bytes(), bytes);
    }

    #[kithara::test]
    fn failed_playback_spill_cannot_reload_superseded_scan() {
        let (root, mut cache, k) = bootk(108, QuotaLru);
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(scan.write(&mut cache, 0, 3, None, &mut ramp), Ok(STORED));
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let playback = cache.writer(&k, Playback).expect("playback");
        assert_eq!(
            playback.write(&mut cache, 0, 8, Some(geometry(8)), &mut ramp),
            Ok(WriteStatus::Resident)
        );
        cache
            .reserve_staging(cache.ram_bytes(), Playback)
            .expect("evict");
        assert_eq!(cache.last_spill_status(), SpillStatus::Unavailable);
        cache.reserve_staging(0, Playback).expect("release");
        assert!(!cache.contains_page(&k, 0));
        assert_eq!(cache.prefetch(&k, [0]), Ok(0));
        drop((playback, scan, cache));
        let mut reopened = open_disk(root.path(), 108, QuotaLru);
        assert_eq!(reopened.prefetch(&k, [0]), Ok(0));
        let writer = scan_writer(&mut reopened, &k);
        assert_eq!(write_ramp(&mut reopened, &writer, 1), STORED);
    }

    #[kithara::test]
    fn playback_retires_conversions_after_native_eviction() {
        let root = tempfile::tempdir().expect("root");
        let mut cache = conv_cache::<f32>(1024 * 1024);
        cache.config.codec = Some(DiskCodec::graph_f32());
        let disk = disk_store(root.path(), cache.pools().clone(), 300, 1, QuotaLru, tok());
        cache.config.disk = Some(Box::new(disk));
        let k = cache.key(TrackScope::new(1), spec()).expect("key");
        let scan = cache.writer(&k, BackgroundScan).expect("scan");
        assert_eq!(
            scan.write(&mut cache, 0, 3, Some(geometry(3)), &mut ramp),
            Ok(STORED)
        );
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let native = cache.resident_bytes();
        let old = cache
            .prepare::<F64Key>(&k, 0..1, Exact)
            .expect("converted scan");
        cache.evict_one().expect("evict native");
        let converted = cache.resident_bytes();
        assert!(converted > 0);
        let playback = cache.writer(&k, Playback).expect("playback");
        assert_eq!(
            playback.write(&mut cache, 0, 8, Some(geometry(8)), &mut ramp),
            Ok(WriteStatus::Resident)
        );
        cache.evict_one().expect("spill");
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let new = cache
            .prepare::<F64Key>(&k, 0..1, Exact)
            .expect("converted playback");
        assert_eq!(new.view(0).expect("page").valid_frames(), 8);
        assert_eq!(new.view(0).expect("page").source_span(), Some(geometry(8)));
        assert_eq!(ch0(&new, 0)[7].get(), 7.);
        assert_eq!(old.view(0).expect("page").source_span(), Some(geometry(3)));
        assert_eq!(ch0(&old, 0)[7].get(), 0.);
        cache.collect();
        assert_eq!(cache.resident_bytes(), native + 2 * converted);
        drop(old);
        cache.collect();
        assert_eq!(cache.resident_bytes(), native + converted);
    }

    #[kithara::test]
    fn lease_only_snapshot_keeps_unlisted_page_charged() {
        let (root, mut cache, k) = bootk(108, QuotaLru);
        drop(cache.writer(&k, Playback).expect("lease"));
        drop(cache);
        let manifest = root.path().join("audio-pages-v2/_index/availability.bin");
        let lease = std::fs::read(&manifest).expect("lease snapshot");
        let mut cache = open_disk(root.path(), 108, QuotaLru);
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &scan, 0), STORED);
        drop((scan, cache));
        std::fs::write(manifest, lease).expect("restore lease snapshot");
        let first = page_file(root.path(), &k, "v1-000000.raw");
        for _ in 0..2 {
            let mut reopened = open_disk(root.path(), 108, QuotaLru);
            let writer = scan_writer(&mut reopened, &k);
            assert_eq!(write_ramp(&mut reopened, &writer, 1), UNAVAILABLE);
            assert_eq!(first.metadata().expect("original page").len(), 108);
            assert!(!page_file(root.path(), &k, "v1-000001.raw").exists());
            assert_eq!(reopened.prefetch(&k, [0]), Ok(0));
        }
    }

    #[kithara::test]
    fn unmapped_scan_cannot_replace_live_playback_geometry() {
        let (root, mut cache, k) = bootk(300, QuotaLru);
        let playback = cache.writer(&k, Playback).expect("playback");
        let span = geometry(8);
        assert_eq!(
            playback.write(&mut cache, 0, 8, Some(span), &mut ramp),
            Ok(WriteStatus::Resident)
        );
        cache.evict_one().expect("spill");
        let path = page_file(root.path(), &k, "v1-000000.raw");
        let original = std::fs::read(&path).expect("mapped page");
        assert_eq!(original.len(), 300);
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &scan, 0), UNAVAILABLE);
        assert_eq!(std::fs::read(path).expect("preserved page"), original);
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        let audio = cache.pin(&k, 0..1).expect("pin");
        assert_eq!(audio.view(0).expect("page").source_span(), Some(span));
        drop(playback);
    }

    #[kithara::test]
    fn oversized_replacement_keeps_the_active_playback_page() {
        let (root, mut cache, k) = bootk(108, QuotaLru);
        let playback = cache.writer(&k, Playback).expect("playback");
        assert_eq!(write_ramp(&mut cache, &playback, 0), WriteStatus::Resident);
        cache.evict_one().expect("spill");
        assert_eq!(cache.last_spill_status(), SpillStatus::Stored);
        let path = page_file(root.path(), &k, "v1-000000.raw");
        let original = std::fs::read(&path).expect("playback page");
        let scan = scan_writer(&mut cache, &k);
        assert_eq!(
            scan.write(&mut cache, 0, 8, Some(geometry(8)), &mut ramp),
            Ok(UNAVAILABLE)
        );
        assert_eq!(std::fs::read(path).expect("preserved page"), original);
        assert_eq!(cache.prefetch(&k, [0]), Ok(1));
        drop(playback);
    }

    #[kithara::test]
    fn corrupt_availability_preserves_disk_charges_until_recovery() {
        let (root, mut cache, first) = bootk(108, QuotaLru);
        seed(&mut cache, &first);
        drop(cache);
        let index = root.path().join("audio-pages-v2/_index");
        let manifest = index.join("availability.bin");
        let saved = std::fs::read(&manifest).expect("availability");
        let lru = std::fs::read(index.join("lru.bin")).expect("lru");
        for bad in [b"broken".as_slice(), b"".as_slice()] {
            std::fs::write(&manifest, bad).expect("corrupt");
            let mut reopened = open_disk(root.path(), 108, QuotaLru);
            let next = key(&reopened, 2, 0, 0);
            let writer = scan_writer(&mut reopened, &next);
            assert_eq!(write_ramp(&mut reopened, &writer, 0), UNAVAILABLE);
            drop((writer, reopened));
            assert_eq!(std::fs::read(&manifest).expect("quarantine"), bad);
            assert_eq!(std::fs::read(index.join("lru.bin")).expect("charges"), lru);
            assert!(page_file(root.path(), &first, "v1-000000.raw").exists());
            assert!(!root_path(root.path(), &next).exists());
        }
        std::fs::write(manifest, saved).expect("restore");
        let mut recovered = open_disk(root.path(), 108, QuotaLru);
        assert_eq!(recovered.prefetch(&first, [0]), Ok(1));
    }

    #[kithara::test]
    fn oversized_scan_preserves_the_only_playback_spill() {
        let root = tempfile::tempdir().expect("dir");
        let mut cache = make_cache(1024 * 1024);
        let disk = disk_store(root.path(), cache.pools().clone(), 108, 1, QuotaLru, tok());
        cache.config.disk = Some(Box::new(disk));
        let [a, b] = [1, 2].map(|id| key(&cache, id, 0, 0));
        let playback = cache.writer(&a, Playback).expect("playback");
        assert_eq!(write_ramp(&mut cache, &playback, 0), WriteStatus::Resident);
        cache.evict_one().expect("spill");
        assert_eq!(cache.last_spill_status(), SpillStatus::Stored);
        drop(playback);
        let scan = scan_writer(&mut cache, &b);
        assert_eq!(
            scan.write(&mut cache, 0, 8, Some(geometry(8)), &mut ramp),
            Ok(UNAVAILABLE)
        );
        assert!(!root_path(root.path(), &b).exists());
        assert_eq!(cache.prefetch(&a, [0]), Ok(1));
    }

    #[kithara::test]
    fn missing_and_corrupt_lru_restore_root_and_byte_limits() {
        for corrupt in [false, true] {
            let (root, mut cache, first) = bootk(108, QuotaLru);
            seed(&mut cache, &first);
            drop(cache);
            let lru = root.path().join("audio-pages-v2/_index/lru.bin");
            if corrupt {
                std::fs::write(lru, b"broken").expect("corrupt");
            } else {
                std::fs::remove_file(lru).expect("remove");
            }
            let mut reopened = if corrupt {
                single_root_cache(root.path(), QuotaLru, tok())
            } else {
                open_disk(root.path(), 108, QuotaLru)
            };
            assert!(page_file(root.path(), &first, "v1-000000.raw").exists());
            let next = key(&reopened, 2, 0, 0);
            seed(&mut reopened, &next);
            assert!(!root_path(root.path(), &first).exists());
            assert_eq!(reopened.prefetch(&next, [0]), Ok(1));
        }
    }

    #[kithara::test]
    fn skipped_scan_preserves_the_only_playback_spill() {
        let root = tempfile::tempdir().expect("dir");
        let mut cache = single_root_cache(root.path(), QuotaLru, tok());
        let [a, b] = [1, 2].map(|id| key(&cache, id, 0, 0));
        let playback = cache.writer(&a, Playback).expect("playback");
        assert_eq!(write_ramp(&mut cache, &playback, 0), WriteStatus::Resident);
        cache.evict_one().expect("spill");
        assert_eq!(cache.last_spill_status(), SpillStatus::Stored);
        drop(playback);
        cache
            .reserve_staging(cache.ram_bytes(), Playback)
            .expect("reserve");
        let scan = scan_writer(&mut cache, &b);
        assert_eq!(write_ramp(&mut cache, &scan, 0), WriteStatus::Skipped);
        cache.reserve_staging(0, Playback).expect("release");
        assert_eq!(cache.prefetch(&a, [0]), Ok(1));
        assert!(!root_path(root.path(), &b).exists());
    }

    #[kithara::test]
    fn oversized_manifest_preserves_charges_and_refuses_new_pages() {
        let (root, mut cache, k) = bootk(108, QuotaLru);
        seed(&mut cache, &k);
        drop(cache);
        let manifest = root.path().join("audio-pages-v2/_index/availability.bin");
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&manifest)
            .expect("manifest");
        file.set_len(2 * 1024 * 1024).expect("oversized manifest");
        drop(file);
        for idx in 1..=2 {
            let mut reopened = open_disk(root.path(), 108, QuotaLru);
            let writer = scan_writer(&mut reopened, &k);
            assert_eq!(write_ramp(&mut reopened, &writer, idx), UNAVAILABLE);
        }
        assert_eq!(
            std::fs::metadata(manifest).expect("manifest").len(),
            2 * 1024 * 1024
        );
        assert!(page_file(root.path(), &k, "v1-000000.raw").exists());
    }

    #[kithara::test]
    fn unleased_ephemeral_writer_cannot_publish_after_capacity_returns() {
        let root = tempfile::tempdir().expect("dir");
        let mut cache = single_root_cache(root.path(), Ephemeral, tok());
        let [a, b] = [1, 2].map(|id| key(&cache, id, 0, 0));
        let held = scan_writer(&mut cache, &a);
        assert_eq!(write_ramp(&mut cache, &held, 0), STORED);
        let blocked = scan_writer(&mut cache, &b);
        assert_eq!(write_ramp(&mut cache, &blocked, 0), UNAVAILABLE);
        drop(held);
        assert_eq!(write_ramp(&mut cache, &blocked, 0), UNAVAILABLE);
        assert_eq!(cache.last_spill_status(), SpillStatus::Unavailable);
        assert_eq!(cache.prefetch(&b, [0]), Ok(0));
        let fresh = scan_writer(&mut cache, &b);
        assert_eq!(write_ramp(&mut cache, &fresh, 0), STORED);
        assert_eq!(cache.prefetch(&b, [0]), Ok(1));
    }

    #[kithara::test]
    fn explicit_eviction_blocks_reuse_until_the_old_root_retires() {
        let (_root, mut cache, k) = bootk(4096, QuotaLru);
        let old = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &old, 0), STORED);
        cache.evict_source(k.source_id());
        let blocked = scan_writer(&mut cache, &k);
        assert_eq!(cache.prefetch(&k, [0]), Ok(0));
        assert_eq!(write_ramp(&mut cache, &blocked, 1), UNAVAILABLE);
        drop(old);
        let fresh = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &fresh, 1), STORED);
        drop((fresh, blocked));
        assert_eq!(cache.prefetch(&k, [0]), Ok(0));
        assert_eq!(cache.prefetch(&k, [1]), Ok(1));
    }

    #[kithara::test]
    fn cancelled_root_releases_the_only_disk_slot_across_reopen() {
        for policy in [Ephemeral, QuotaLru] {
            let root = tempfile::tempdir().expect("dir");
            let cancel = tok();
            let mut cache = single_root_cache(root.path(), policy, cancel.clone());
            let first = key(&cache, 1, 0, 0);
            let writer = scan_writer(&mut cache, &first);
            assert_eq!(write_ramp(&mut cache, &writer, 0), STORED);
            cancel.cancel();
            drop((writer, cache));
            assert_eq!(root_path(root.path(), &first).exists(), policy == QuotaLru);
            let mut reopened = single_root_cache(root.path(), policy, tok());
            let second = key(&reopened, 2, 0, 0);
            let replacement = scan_writer(&mut reopened, &second);
            assert_eq!(write_ramp(&mut reopened, &replacement, 0), STORED);
            assert_eq!(reopened.prefetch(&second, [0]), Ok(1));
            assert!(!root_path(root.path(), &first).exists());
        }
    }

    #[kithara::test]
    fn reopened_ephemeral_writer_survives_concurrent_retirement() {
        let (root, mut cache, k) = bootk(4096, Ephemeral);
        let old = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &old, 0), STORED);
        let retiring = kithara_platform::thread::spawn(move || drop(old));
        let current = scan_writer(&mut cache, &k);
        assert_eq!(write_ramp(&mut cache, &current, 1), STORED);
        retiring.join().expect("retire");
        assert_eq!(cache.prefetch(&k, [1]), Ok(1));
        drop(current);
        assert!(!root_path(root.path(), &k).exists());
    }

    #[kithara::test]
    fn two_roots_fit_before_the_oldest_is_evicted() {
        let root = tempfile::tempdir().expect("dir");
        let mut cache = make_cache(1024 * 1024);
        let disk = disk_store(root.path(), cache.pools().clone(), 4096, 2, QuotaLru, tok());
        cache.config.disk = Some(Box::new(disk));
        let [a, b, c] = [1, 2, 3].map(|id| key(&cache, id, 0, 0));
        seed(&mut cache, &a);
        seed(&mut cache, &b);
        assert!(root_path(root.path(), &a).exists());
        seed(&mut cache, &c);
        assert_eq!(cache.prefetch(&a, [0]), Ok(0));
        assert_eq!(cache.prefetch(&b, [0]), Ok(1));
        assert_eq!(cache.prefetch(&c, [0]), Ok(1));
    }

    #[kithara::test(cfg(unix))]
    fn failed_invalidation_quarantine_survives_disk_reopen() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let chmod = |p: &Path, m| fs::set_permissions(p, PermissionsExt::from_mode(m));
        let pin = |p: &Path| {
            let _ = fs::remove_file(p);
            fs::create_dir_all(p.join("pin")).unwrap();
        };
        let unpin = |p: &Path, b: &[u8]| {
            fs::remove_dir_all(p).unwrap();
            fs::write(p, b).unwrap();
        };
        let pf0 =
            |p: &Path, b: u64, k: &MaterializationKey| open_disk(p, b, QuotaLru).prefetch(k, [0]);
        let w_scan = |c: &mut AudioCache<Pools>, k: &MaterializationKey| {
            scan_writer(c, k).write(c, 0, 3, Some(geometry(3)), &mut ramp)
        };
        let w_play = |c: &mut AudioCache<Pools>, k: &MaterializationKey| {
            c.writer(k, Playback)
                .unwrap()
                .write(c, 0, 8, Some(geometry(8)), &mut ramp)
        };
        for lock_index in [false, true] {
            let (root, mut cache, k) = bootk(300, QuotaLru);
            assert_eq!(w_scan(&mut cache, &k), Ok(STORED));
            let path = page_file(root.path(), &k, "v1-000000.raw");
            let idx = root.path().join("audio-pages-v2/_index");
            let dir = path.parent().unwrap().to_path_buf();
            let q = idx.join("quarantine.v1");
            let _ = (chmod(&path, 0o444).unwrap(), chmod(&dir, 0o555).unwrap());
            if lock_index {
                let _ = (chmod(&q, 0o444).unwrap(), chmod(&idx, 0o555).unwrap());
            }
            assert_eq!(w_play(&mut cache, &k), Ok(WriteStatus::Resident));
            drop(cache);
            assert_eq!(pf0(root.path(), 300, &k), Ok(0));
            let _ = (chmod(&dir, 0o755).unwrap(), chmod(&path, 0o644));
            if lock_index {
                let _ = (chmod(&idx, 0o755).unwrap(), chmod(&q, 0o644).unwrap());
            }
            let mut ro = open_disk(root.path(), 300, QuotaLru);
            assert!(ro.prefetch(&k, [0]) == Ok(0) && ro.pin(&k, 0..1).unwrap().view(0).is_none());
        }
        let (r2, mut c2, k2) = bootk(300, QuotaLru);
        seed(&mut c2, &k2);
        let pools = c2.pools().clone();
        drop(c2);
        let v2 = r2.path().join("audio-pages-v2");
        pin(&v2.join("_index/quarantine.v1"));
        pin(&v2.join(".quarantine"));
        let root = r2.path().into();
        let b = AssetStore::builder(pools).backend(StorageBackend::Disk { root });
        let cfg = b.max_bytes(300).max_assets(8).cancel(tok()).into_config();
        assert!(matches!(AudioDisk::open(cfg, QuotaLru), Err(DiskPage)));
        let mut ram = make_cache(1024 * 1024);
        let rk = key(&ram, 1, 0, 0);
        let mem = ram.materialize(&rk, 8, &mut ramp).unwrap();
        assert!(mem.view(0).is_some());
        let (r3, mut c3) = boot(900, QuotaLru);
        let [ka, kb, kc] = [1, 2, 3].map(|id| key(&c3, id, 0, 0));
        for k in [&ka, &kb] {
            assert_eq!(w_scan(&mut c3, k), Ok(STORED));
        }
        drop(c3);
        let mut c3 = open_disk(r3.path(), 900, QuotaLru);
        let mut saved = Vec::new();
        for k in [&ka, &kb] {
            let p = page_file(r3.path(), k, "v1-000000.raw");
            saved.push((p.clone(), fs::read(&p).unwrap()));
            pin(&p);
            assert_eq!(w_play(&mut c3, k), Ok(WriteStatus::Resident));
        }
        c3.evict_source(99);
        assert_eq!(w_scan(&mut c3, &kc), Ok(STORED));
        drop(c3);
        for (p, bytes) in &saved {
            unpin(p, bytes);
        }
        let q3 = r3.path().join("audio-pages-v2/_index/quarantine.v1");
        let raw = fs::read_to_string(&q3).unwrap();
        assert!(raw.starts_with("CLEAN\n") && raw.contains("\nEND 2 "));
        let prefix = format!("{}\n", raw.lines().take(2).collect::<Vec<_>>().join("\n"));
        for bad in [prefix.as_str(), "CLEAN\n", "bad"] {
            fs::write(&q3, bad).unwrap();
            assert!(pf0(r3.path(), 900, &ka) == Ok(0) && pf0(r3.path(), 900, &kb) == Ok(0));
        }
        let _ = (fs::write(&q3, raw).unwrap(), chmod(&q3, 0o000).unwrap());
        assert_eq!(pf0(r3.path(), 900, &ka), Ok(0));
        assert_eq!(pf0(r3.path(), 900, &ka), Ok(0));
        let (r4, mut c4, k4) = bootk(300, QuotaLru);
        assert_eq!(w_scan(&mut c4, &k4), Ok(STORED));
        drop(c4);
        let p4 = page_file(r4.path(), &k4, "v1-000000.raw");
        let idx4 = r4.path().join("audio-pages-v2/_index");
        let (av4, q4) = (idx4.join("availability.bin"), idx4.join("quarantine.v1"));
        let (pb, ab) = (fs::read(&p4).unwrap(), fs::read(&av4).unwrap());
        let mut c4 = open_disk(r4.path(), 300, QuotaLru);
        pin(&av4);
        assert_eq!(w_play(&mut c4, &k4), Ok(WriteStatus::Resident));
        c4.evict_source(k4.source_id());
        drop(c4);
        assert!(fs::read_to_string(&q4).unwrap().contains("\nEND 1 "));
        let _ = (unpin(&av4, &ab), pin(&p4));
        assert_eq!(pf0(r4.path(), 300, &k4), Ok(0));
        assert!(fs::read_to_string(&q4).unwrap().contains("\nEND 1 "));
        let _ = (unpin(&p4, &pb), fs::write(&av4, ab).unwrap());
        let mut ro4 = open_disk(r4.path(), 300, QuotaLru);
        assert!(ro4.prefetch(&k4, [0]) == Ok(0) && !p4.exists());
        assert_eq!(w_scan(&mut ro4, &k4), Ok(STORED));
        drop(ro4);
        assert!(fs::read_to_string(&q4).unwrap().contains("\nEND 0 "));
        let ab5 = fs::read(&av4).unwrap();
        fs::write(&av4, b"broken").unwrap();
        drop(open_disk(r4.path(), 300, QuotaLru));
        assert!(fs::read_to_string(q4).unwrap().starts_with("CLEAN\n"));
        let mut c5 = open_disk(r4.path(), 300, QuotaLru);
        assert_eq!(w_play(&mut c5, &k4), Ok(WriteStatus::Resident));
        drop(c5);
        fs::write(av4, ab5).unwrap();
        assert_eq!(pf0(r4.path(), 300, &k4), Ok(0));
    }

    #[kithara::test]
    fn mapped_spill_reopen_and_corruption_preserve_geometry_and_prior_pins() {
        for policy in [Playback, BackgroundScan] {
            for frames in [3, 8] {
                let (root, mut cache, k) = bootk(300, QuotaLru);
                cache.config.ram_bytes = 64;
                let other = key(&cache, 2, 0, 0);
                let mut held = cache.materialize(&other, 8, &mut ramp).expect("prior pin");
                let span = geometry(u64::try_from(frames).expect("frames"));
                let writer = cache.writer(&k, policy).expect("writer");
                writer
                    .write(&mut cache, 0, frames, Some(span), &mut ramp)
                    .expect("write");
                if policy == Playback {
                    cache.evict_one().expect("spill");
                }
                for invalid_count in [false, true] {
                    overwrite_disk_page(root.path(), &k, 0, |bytes| {
                        if invalid_count {
                            bytes[12..20].copy_from_slice(&0_u64.to_le_bytes());
                        } else {
                            bytes[76] ^= 1;
                        }
                    });
                    eq_err(cache.prefetch_replacing(&k, [0], Some(&mut held)), DiskPage);
                    assert!(held.view(0).is_some());
                    writer
                        .write(&mut cache, 0, frames, Some(span), &mut ramp)
                        .expect("republish at quota");
                    if policy == Playback {
                        cache.evict_one().expect("spill");
                    }
                }
                assert_eq!(cache.prefetch(&k, [0]), Ok(1));
                let audio = cache.pin(&k, 0..1).expect("mapped pin");
                assert_eq!(
                    (
                        audio.view(0).expect("view").source_span(),
                        audio.view(0).expect("view").valid_frames()
                    ),
                    (Some(span), frames)
                );
                drop((audio, held, writer, cache));
                let mut cache = open_disk(root.path(), 300, QuotaLru);
                assert_eq!(cache.prefetch(&k, [0]), Ok(1));
                assert_eq!(
                    cache
                        .pin(&k, 0..1)
                        .expect("reopen")
                        .view(0)
                        .expect("view")
                        .source_span(),
                    Some(span)
                );
            }
        }
    }
}
