use core::{f64::consts::TAU, num::NonZeroU32};

use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioProducer, CacheError, MaterializationKey, MaterializedAudio,
    PageView, TrackScope,
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::CancelScope;
use kithara_signal::{AudioSpec, ChannelLayout};
use num_traits::ToPrimitive;

use super::{
    consts,
    node::{Envelope, Shape},
};

/// The exact `f64` value of an operand as three `f32` planes. A page holds
/// only `f32`, so an operand the callback must reproduce bit for bit travels
/// as its head, middle and tail. Each step subtracts a value that fits, so the
/// three parts add back to the original without rounding.
pub(super) fn split(value: f64) -> [f32; 3] {
    let head = value.to_f32().unwrap_or_default();
    let rest = value - f64::from(head);
    let middle = rest.to_f32().unwrap_or_default();
    let tail = rest - f64::from(middle);
    [head, middle, tail.to_f32().unwrap_or_default()]
}

fn join(head: f32, middle: f32, tail: f32) -> f64 {
    f64::from(head) + f64::from(middle) + f64::from(tail)
}

/// The off-RT producer of one click page. It writes twelve planes: the sine
/// of each click kind, the tone and the duck, each as three parts. A page
/// carries no level, so one page serves every level the callback applies.
struct ClickProducer {
    envelope: Envelope,
    beat_cycles: f64,
    downbeat_cycles: f64,
}

impl ClickProducer {
    fn new(rate: f64, shape: Shape) -> Self {
        Self {
            envelope: Envelope::new(shape, rate),
            beat_cycles: consts::BEAT_HZ / rate,
            downbeat_cycles: consts::DOWNBEAT_HZ / rate,
        }
    }

    /// `operand` at `elapsed` frames after the click starts. The duck is the
    /// duck of a click that rises from silence.
    fn operand(&self, operand: Operand, elapsed: f64) -> f64 {
        match operand {
            Operand::BeatSine => (TAU * (elapsed * self.beat_cycles).fract()).sin(),
            Operand::DownbeatSine => (TAU * (elapsed * self.downbeat_cycles).fract()).sin(),
            Operand::Tone => self.envelope.at(elapsed, 0.0).0,
            Operand::Duck => self.envelope.at(elapsed, 0.0).1,
        }
    }
}

/// One value the callback reads from a click page for each frame.
#[derive(Clone, Copy, Debug)]
pub(super) enum Operand {
    BeatSine,
    DownbeatSine,
    Tone,
    Duck,
}

impl AudioProducer<f32> for ClickProducer {
    fn sample(&mut self, frame: usize, channel: usize) -> Result<f32, CacheError> {
        let (Some(elapsed), Some(operand)) = (
            frame.to_f64(),
            consts::OPERANDS.get(channel / consts::PLANE_PARTS),
        ) else {
            return Err(CacheError::Configuration);
        };
        split(self.operand(*operand, elapsed))
            .get(channel % consts::PLANE_PARTS)
            .copied()
            .ok_or(CacheError::Configuration)
    }
}

/// Borrowed planes of the pinned click page and the frames they cover.
pub(super) struct Planes<'page> {
    pub(super) beat_sine: [&'page [f32]; 3],
    pub(super) downbeat_sine: [&'page [f32]; 3],
    pub(super) tone: [&'page [f32]; 3],
    pub(super) duck: [&'page [f32]; 3],
    /// Share of the mix the duck takes away.
    pub(super) depth: f64,
    /// Frames of the rise.
    pub(super) attack: usize,
    /// Frames of the whole click and its duck.
    pub(super) frames: usize,
}

impl Planes<'_> {
    /// The duck at `index`. During the rise it blends from the duck the
    /// click takes over. After the rise it is the pinned duck.
    pub(super) fn duck_at(&self, index: usize, from: f64, tone: f64, duck: f64) -> f64 {
        if index < self.attack {
            from.mul_add(1.0 - tone, tone)
        } else {
            duck
        }
    }
}

fn parts<'page>(page: &PageView<'page, f32>, head: usize) -> Option<[&'page [f32]; 3]> {
    let mut planes = (head..head + consts::PLANE_PARTS).map(|channel| page.channel(channel).ok());
    Some([planes.next()??, planes.next()??, planes.next()??])
}

pub(super) fn parts_at(planes: &[&[f32]; 3], index: usize) -> Option<f64> {
    let [head, middle, tail] = planes;
    Some(join(
        *head.get(index)?,
        *middle.get(index)?,
        *tail.get(index)?,
    ))
}

/// The pinned click page at one stream rate.
struct Pinned {
    audio: MaterializedAudio,
    rate: NonZeroU32,
    attack: usize,
    frames: usize,
}

/// The click cache of one click shape. Its page geometry fits a click at the
/// session maximum rate, so a page at any allowed rate takes the same pooled
/// storage.
///
/// Each stream rate has its own content key. A rate change unpins and evicts
/// the old page before it renders the page for the new key. The old storage
/// so returns to the pool before the new page takes it.
pub(super) struct Bank<S>
where
    S: Send + Sync + 'static,
{
    cache: AudioCache<S>,
    scope: CancelScope,
    shape: Shape,
    max_rate: NonZeroU32,
    pinned: Option<Pinned>,
}

impl<S> Bank<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    /// Open the click cache on `pools` with pages sized for `max_rate`.
    ///
    /// # Errors
    ///
    /// Returns an error when the page geometry is invalid.
    pub(super) fn try_new(
        pools: &PoolRegion<S>,
        max_rate: NonZeroU32,
        shape: Shape,
    ) -> Result<Self, CacheError> {
        let frames = Envelope::new(shape, f64::from(max_rate.get()))
            .frames()
            .to_usize()
            .ok_or(CacheError::Configuration)?;
        let scope = CancelScope::new(None);
        let cache = AudioCache::try_new::<f32>(
            AudioCacheConfig::new(pools.stats().max_bytes, frames),
            pools.clone(),
            &scope.token(),
        )?;
        Ok(Self {
            cache,
            scope,
            shape,
            max_rate,
            pinned: None,
        })
    }

    /// The content key of the click page at `rate`.
    ///
    /// # Errors
    ///
    /// Returns an error when the page geometry does not fit the cache.
    fn key(&self, rate: NonZeroU32) -> Result<MaterializationKey, CacheError> {
        let spec = AudioSpec::new(ChannelLayout::unspecified(consts::CLICK_PLANES), rate);
        let scope = TrackScope::new(consts::CLICK_SOURCE).with_params_hash(params(self.shape));
        self.cache.key(scope, spec)
    }

    pub(super) fn rate(&self) -> Option<NonZeroU32> {
        self.pinned.as_ref().map(|pinned| pinned.rate)
    }

    /// Pin the click page for `rate`. An unchanged rate keeps its page.
    ///
    /// # Errors
    ///
    /// Returns an error when `rate` exceeds the session maximum, the cache is
    /// cancelled, or the pool cannot hold the page. The bank then holds no
    /// page.
    pub(super) fn retune(&mut self, rate: NonZeroU32) -> Result<(), CacheError> {
        if self.rate() == Some(rate) {
            return Ok(());
        }
        if rate > self.max_rate {
            self.retire();
            return Err(CacheError::Configuration);
        }
        let mut producer = ClickProducer::new(f64::from(rate.get()), self.shape);
        self.publish(rate, &mut producer)
    }

    /// Unpin the current page and evict its key. This also cancels a write
    /// that is still open for the click source.
    fn retire(&mut self) {
        self.pinned = None;
        self.cache.evict_source(consts::CLICK_SOURCE);
    }

    /// Retire the current page, then pin the page that `producer` renders
    /// for `rate`.
    ///
    /// # Errors
    ///
    /// Returns an error when the cache is cancelled, the producer fails, or
    /// the pool cannot hold the page.
    pub(super) fn publish<P>(
        &mut self,
        rate: NonZeroU32,
        producer: &mut P,
    ) -> Result<(), CacheError>
    where
        P: AudioProducer<f32>,
    {
        self.retire();
        let envelope = Envelope::new(self.shape, f64::from(rate.get()));
        let (Some(attack), Some(frames)) =
            (envelope.attack.to_usize(), envelope.frames().to_usize())
        else {
            return Err(CacheError::Configuration);
        };
        let key = self.key(rate)?;
        let audio = self.cache.materialize(&key, frames, producer)?;
        self.pinned = Some(Pinned {
            audio,
            rate,
            attack,
            frames,
        });
        Ok(())
    }

    pub(super) fn planes(&self) -> Option<Planes<'_>> {
        let pinned = self.pinned.as_ref()?;
        let page = pinned.audio.view(0)?;
        Some(Planes {
            beat_sine: parts(&page, consts::BEAT_SINE_HEAD)?,
            downbeat_sine: parts(&page, consts::DOWNBEAT_SINE_HEAD)?,
            tone: parts(&page, consts::TONE_HEAD)?,
            duck: parts(&page, consts::DUCK_HEAD)?,
            depth: self.shape.depth,
            attack: pinned.attack,
            frames: pinned.frames,
        })
    }
}

impl<S> Drop for Bank<S>
where
    S: Send + Sync + 'static,
{
    fn drop(&mut self) {
        self.scope.cancel();
    }
}

fn params(shape: Shape) -> u64 {
    [shape.depth, shape.decay, shape.hold, shape.release]
        .into_iter()
        .fold(0, |hash, value| {
            hash.rotate_left(consts::HASH_ROTATION) ^ value.to_bits()
        })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;
    use crate::rt::metronome::MetronomeConfig;

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(44_100).expect("test rate")
    }

    fn click_planes<S>(bank: &Bank<S>) -> Planes<'_>
    where
        S: HasPool<f32> + Send + Sync + 'static,
    {
        bank.planes().expect("pinned planes")
    }

    #[kithara::test]
    fn a_click_page_renders_once_per_rate_and_returns_its_storage_on_a_change() {
        let region = pools();
        let max = NonZeroU32::new(96_000).expect("session maximum");
        let shape = Shape::new(MetronomeConfig::default());
        let mut bank = Bank::try_new(&region, max, shape).expect("click cache");
        bank.retune(rate()).expect("first page");
        let first = click_planes(&bank).tone[0].as_ptr();
        let reserved = region.stats();
        bank.retune(rate()).expect("unchanged rate");
        assert_eq!(
            click_planes(&bank).tone[0].as_ptr(),
            first,
            "an unchanged rate keeps its page"
        );
        let mut previous = bank.key(rate()).expect("first key");
        for hz in [48_000, 96_000] {
            let next = NonZeroU32::new(hz).expect("restart rate");
            bank.retune(next)
                .expect("a rate within the session maximum");
            let key = bank.key(next).expect("restart key");
            assert_ne!(key, previous, "{hz} Hz mints its own key");
            assert!(bank.cache.contains_page(&key, 0), "{hz} Hz pins its page");
            assert!(
                !bank.cache.contains_page(&previous, 0),
                "{hz} Hz evicts the superseded page"
            );
            assert_eq!(
                region.stats(),
                reserved,
                "{hz} Hz reuses the pooled storage"
            );
            previous = key;
        }
    }

    #[kithara::test]
    fn a_cancelled_click_cache_publishes_no_page() {
        let max = NonZeroU32::new(48_000).expect("session maximum");
        let shape = Shape::new(MetronomeConfig::default());
        let mut bank = Bank::try_new(&pools(), max, shape).expect("click cache");
        bank.retune(rate()).expect("first page");
        bank.scope.cancel();
        assert_eq!(bank.retune(max), Err(CacheError::Cancelled));
        assert!(
            bank.planes().is_none(),
            "a cancelled cache holds no click page"
        );
    }

    #[kithara::test]
    fn a_split_duck_adds_back_to_itself_exactly() {
        for (index, value) in [0.0, 0.5, 1.0, 0.1, 1.0 / 3.0, 1e-9, 0.999_999_999]
            .into_iter()
            .enumerate()
        {
            let [head, middle, tail] = split(value);
            assert_eq!(
                join(head, middle, tail).to_bits(),
                value.to_bits(),
                "plane {index} of {value} adds back to itself"
            );
        }
    }
}
