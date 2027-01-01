use core::{
    f64::consts::{PI, TAU},
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use firewheel::{
    StreamInfo,
    channel_config::{ChannelConfig, ChannelCount},
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcStreamCtx, ProcessStatus,
    },
};
use kithara_audio_cache::{
    AudioCache, AudioCacheConfig, AudioProducer, CacheError, MaterializationKey, MaterializedAudio,
    PageView, TrackScope,
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_config::Config;
use kithara_dsp::delay::DelayLine;
use kithara_effects::{CeilingGlide, LimiterConfig};
use kithara_platform::{CancelScope, time::Duration};
use kithara_render::rt::read_render_context;
use kithara_signal::{AudioSpec, ChannelLayout, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::spans::{Span, applied_spans};
use crate::{PlayError, api::SESSION_BEATS_PER_BAR};

mod consts {
    use core::num::NonZeroUsize;

    use kithara_platform::time::Duration;

    use super::Operand;

    pub(super) const BEAT_HZ: f64 = 1_760.0;
    pub(super) const DOWNBEAT_HZ: f64 = 2_200.0;
    /// Rise of a click and its duck from silence to peak. A
    /// raised-cosine rise and fall keep both band-limited.
    ///
    /// Between samples, duck modulation folds content near Nyquist over the
    /// limiter's true-peak ceiling. Only the rise sets how much; fall,
    /// hold, and release add nothing. With a ceiling tone at 44.1 kHz,
    /// worst phase, full duck, and ceiling click: ~0.0001 dB at DC and
    /// <0.001 dB to 16 kHz. Peaks stay <0.01 dB to 20 kHz, <0.04 dB to
    /// 21 kHz, and ~3.7 dB at 22 kHz.
    pub(super) const ATTACK_SECONDS: f64 = 0.002;
    pub(super) const BEAT_RATIO: f64 = 0.625;
    pub(super) const DEFAULT_ENABLED: bool = false;
    pub(super) const DEFAULT_LEVEL: f32 = 1.0;
    pub(super) const DEFAULT_DUCK: f32 = 1.0;
    pub(super) const DEFAULT_DECAY: Duration = Duration::from_millis(35);
    pub(super) const DEFAULT_HOLD: Duration = Duration::from_millis(20);
    pub(super) const DEFAULT_RELEASE: Duration = Duration::from_millis(80);
    pub(super) const MIN_DECAY: Duration = Duration::from_millis(8);
    pub(super) const MAX_DECAY: Duration = Duration::from_millis(50);
    pub(super) const MAX_HOLD: Duration = Duration::from_secs(1);
    pub(super) const MIN_RELEASE: Duration = Duration::from_millis(8);
    pub(super) const MAX_RELEASE: Duration = Duration::from_secs(1);
    pub(super) const DELAY_CHUNK_FRAMES: usize = 256;
    pub(super) const PAIR: NonZeroUsize = match NonZeroUsize::new(2) {
        Some(value) => value,
        None => unreachable!(),
    };
    pub(super) const IDENTITY_GAIN: [f32; DELAY_CHUNK_FRAMES] = [1.0; DELAY_CHUNK_FRAMES];
    pub(super) const IDENTITY_CLICK: [f32; DELAY_CHUNK_FRAMES] = [-0.0; DELAY_CHUNK_FRAMES];
    /// Planes of one click page. Each operand the callback needs travels as
    /// its exact `f64` value split into three `f32` parts.
    pub(super) const PLANE_PARTS: usize = 3;
    pub(super) const CLICK_PLANES: u16 = 12;
    pub(super) const BEAT_SINE_HEAD: usize = 0;
    pub(super) const DOWNBEAT_SINE_HEAD: usize = 3;
    pub(super) const TONE_HEAD: usize = 6;
    pub(super) const DUCK_HEAD: usize = 9;
    pub(super) const CLICK_SOURCE: u64 = 1;
    pub(super) const HASH_ROTATION: u32 = 7;
    /// The operands in the plane order of a click page.
    pub(super) const OPERANDS: [Operand; 4] = [
        Operand::BeatSine,
        Operand::DownbeatSine,
        Operand::Tone,
        Operand::Duck,
    ];
}

/// How the Host metronome sounds. A click is a sine tone with a 2 ms
/// raised-cosine rise and fall. Under it, the mix ducks with the same
/// rise, holds through fall and hold, and returns with a raised-cosine
/// release. A duck at least as deep as the level keeps the sum under
/// the limiter ceiling at every sample. A shallower duck lets a loud
/// mix plus the click pass the ceiling.
///
/// The builder accepts any values. When the Host starts, it checks
/// them against each field's bounds and returns
/// [`PlayError::InvalidParameter`] naming `metronome_level`,
/// `metronome_duck`, `metronome_decay`, `metronome_hold`, or
/// `metronome_release`.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(
    default,
    builder(state_mod(vis = "pub")),
    check(error = PlayError),
    fields(value, get(copy))
)]
#[non_exhaustive]
pub struct MetronomeConfig {
    #[config(live, builder(default = consts::DEFAULT_ENABLED))]
    enabled: bool,
    /// Peak of a downbeat click as a share of the limiter ceiling, above
    /// zero and at most one. A beat click peaks at five eighths of it.
    #[config(live, check = Self::level_bounds, builder(default = consts::DEFAULT_LEVEL))]
    level: f32,
    /// Share of the mix the duck takes away while the click sounds, from
    /// zero to one: one mutes the mix, zero leaves it whole.
    #[config(check = Self::duck_bounds, builder(default = consts::DEFAULT_DUCK))]
    duck: f32,
    /// Fall of a click from its peak back to silence, 8 to 50 ms.
    #[config(check = Self::decay_bounds, builder(default = consts::DEFAULT_DECAY))]
    decay: Duration,
    /// How long the duck keeps the mix down after the click has fallen, at
    /// most 1 s.
    #[config(check = Self::hold_bounds, builder(default = consts::DEFAULT_HOLD))]
    hold: Duration,
    /// How long the duck takes to return the mix after its hold, 8 ms to 1 s.
    #[config(check = Self::release_bounds, builder(default = consts::DEFAULT_RELEASE))]
    release: Duration,
}

impl MetronomeConfig {
    fn decay_bounds(decay: Duration) -> Result<Duration, PlayError> {
        let valid = (consts::MIN_DECAY..=consts::MAX_DECAY).contains(&decay);
        bounded(valid, "metronome_decay", decay.as_secs_f32(), decay)
    }

    fn duck_bounds(duck: f32) -> Result<f32, PlayError> {
        bounded((0.0..=1.0).contains(&duck), "metronome_duck", duck, duck)
    }

    fn hold_bounds(hold: Duration) -> Result<Duration, PlayError> {
        bounded(
            hold <= consts::MAX_HOLD,
            "metronome_hold",
            hold.as_secs_f32(),
            hold,
        )
    }

    fn level_bounds(level: f32) -> Result<f32, PlayError> {
        bounded(level > 0.0 && level <= 1.0, "metronome_level", level, level)
    }

    fn release_bounds(release: Duration) -> Result<Duration, PlayError> {
        let valid = (consts::MIN_RELEASE..=consts::MAX_RELEASE).contains(&release);
        bounded(valid, "metronome_release", release.as_secs_f32(), release)
    }
}

fn bounded<T>(valid: bool, name: &str, value: f32, field: T) -> Result<T, PlayError> {
    if valid {
        Ok(field)
    } else {
        Err(PlayError::InvalidParameter {
            name: name.to_owned(),
            value,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    depth: f64,
    decay: f64,
    hold: f64,
    release: f64,
}

impl Shape {
    fn new(config: MetronomeConfig) -> Self {
        Self {
            depth: f64::from(config.duck),
            decay: config.decay.as_secs_f64(),
            hold: config.hold.as_secs_f64(),
            release: config.release.as_secs_f64(),
        }
    }
}

/// The Host metronome between the limiter and `graph_out`. It clicks on
/// every session beat when applied settings switch it on and the
/// transport runs. A click uses the level from when it starts and the
/// limiter ceiling when it leaves.
///
/// The limiter's mix trails the session by its lookahead. The metronome
/// delays its duck and click by the same frames so both align with the
/// music they were rendered for.
///
/// The click and its duck come from one pinned [`MaterializedAudio`] page.
/// The processor renders that page off the audio thread for each stream
/// rate. The callback reads the page and runs no trigonometry.
#[derive_where::derive_where(Clone, Debug)]
pub(crate) struct MetronomeNode<S> {
    shape: Shape,
    limiter: LimiterConfig,
    max_rate: NonZeroU32,
    pools: PoolRegion<S>,
}

impl<S> MetronomeNode<S> {
    pub(crate) fn new(
        config: MetronomeConfig,
        limiter: LimiterConfig,
        max_rate: NonZeroU32,
        pools: PoolRegion<S>,
    ) -> Self {
        Self {
            shape: Shape::new(config),
            limiter,
            max_rate,
            pools,
        }
    }
}

struct Envelope {
    attack: f64,
    decay: f64,
    hold: f64,
    release: f64,
}

impl Envelope {
    fn new(shape: Shape, rate: f64) -> Self {
        Self {
            attack: (consts::ATTACK_SECONDS * rate).round().max(1.0),
            decay: (shape.decay * rate).round().max(1.0),
            hold: (shape.hold * rate).round(),
            release: (shape.release * rate).round().max(1.0),
        }
    }

    fn at(&self, elapsed: f64, from: f64) -> (f64, f64) {
        let fallen = elapsed - self.attack;
        let released = fallen - self.decay - self.hold;
        if elapsed < self.attack {
            let rise = 0.5 * (1.0 - (PI * elapsed / self.attack).cos());
            (rise, from.mul_add(1.0 - rise, rise))
        } else if fallen < self.decay {
            (0.5 * (1.0 + (PI * fallen / self.decay).cos()), 1.0)
        } else if released < 0.0 {
            (0.0, 1.0)
        } else if released < self.release {
            (0.0, 0.5 * (1.0 + (PI * released / self.release).cos()))
        } else {
            (0.0, 0.0)
        }
    }

    fn frames(&self) -> f64 {
        self.attack + self.decay + self.hold + self.release
    }
}

/// The exact `f64` value of an operand as three `f32` planes. A page holds
/// only `f32`, so an operand the callback must reproduce bit for bit travels
/// as its head, middle and tail. Each step subtracts a value that fits, so the
/// three parts add back to the original without rounding.
fn split(value: f64) -> [f32; 3] {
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
enum Operand {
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
struct Planes<'page> {
    beat_sine: [&'page [f32]; 3],
    downbeat_sine: [&'page [f32]; 3],
    tone: [&'page [f32]; 3],
    duck: [&'page [f32]; 3],
    /// Share of the mix the duck takes away.
    depth: f64,
    /// Frames of the rise.
    attack: usize,
    /// Frames of the whole click and its duck.
    frames: usize,
}

impl Planes<'_> {
    /// The duck at `index`. During the rise it blends from the duck the
    /// click takes over. After the rise it is the pinned duck.
    fn duck_at(&self, index: usize, from: f64, tone: f64, duck: f64) -> f64 {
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

fn parts_at(planes: &[&[f32]; 3], index: usize) -> Option<f64> {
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
/// thus returns to the pool before the new page takes it.
struct Bank<S>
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
    fn try_new(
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

    fn rate(&self) -> Option<NonZeroU32> {
        self.pinned.as_ref().map(|pinned| pinned.rate)
    }

    /// Pin the click page for `rate`. An unchanged rate keeps its page.
    ///
    /// # Errors
    ///
    /// Returns an error when `rate` exceeds the session maximum, the cache is
    /// cancelled, or the pool cannot hold the page. The bank then holds no
    /// page.
    fn retune(&mut self, rate: NonZeroU32) -> Result<(), CacheError> {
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
    fn publish<P>(&mut self, rate: NonZeroU32, producer: &mut P) -> Result<(), CacheError>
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

    fn planes(&self) -> Option<Planes<'_>> {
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

#[derive(Clone, Copy, Debug)]
struct Click {
    /// Frames taken from the pinned page so far.
    index: usize,
    /// The level this click sounds at.
    level: f32,
    from: f64,
    downbeat: bool,
}

impl Click {
    const fn new(downbeat: bool, level: f32, from: f64) -> Self {
        Self {
            index: 0,
            level,
            from,
            downbeat,
        }
    }

    fn peak(&self) -> f64 {
        let peak = f64::from(self.level);
        if self.downbeat {
            peak
        } else {
            peak * consts::BEAT_RATIO
        }
    }

    /// The duck this click holds at its next frame.
    fn duck(&self, planes: &Planes<'_>) -> f64 {
        if self.index >= planes.frames {
            return 0.0;
        }
        let (Some(tone), Some(duck)) = (
            parts_at(&planes.tone, self.index),
            parts_at(&planes.duck, self.index),
        ) else {
            return 0.0;
        };
        planes.duck_at(self.index, self.from, tone, duck)
    }

    fn render(&mut self, gain: &mut [f32], click: &mut [f32], planes: &Planes<'_>) -> bool {
        let peak = self.peak();
        let sines = if self.downbeat {
            &planes.downbeat_sine
        } else {
            &planes.beat_sine
        };
        for (gain, click) in gain.iter_mut().zip(click) {
            if self.index >= planes.frames {
                break;
            }
            let (Some(sine), Some(tone), Some(duck)) = (
                parts_at(sines, self.index),
                parts_at(&planes.tone, self.index),
                parts_at(&planes.duck, self.index),
            ) else {
                return false;
            };
            let duck = planes.duck_at(self.index, self.from, tone, duck);
            self.index += 1;
            *gain = (1.0 - planes.depth * duck).to_f32().unwrap_or_default();
            *click = (peak * sine * tone).to_f32().unwrap_or_default();
        }
        self.index < planes.frames
    }
}

#[derive(Debug, Default)]
struct Metronome {
    click: Option<Click>,
    /// The next session beat owed a click while the transport runs from
    /// [`Self::reached`]. A beat is owed by ordinal, not rounded frame.
    /// A route restart rounds beats on the new rate's grid, which can move
    /// a beat across the restart frame either way.
    owed: Option<i64>,
    /// The session beat the last rendered block ended on. A block starting
    /// anywhere else follows a seek or a stretch the metronome did not
    /// render, so no beat before it is owed.
    reached: Option<SessionBeat>,
}

impl Metronome {
    fn continue_click(&mut self, gain: &mut [f32], click: &mut [f32], planes: Option<&Planes<'_>>) {
        if let Some(sounding) = self.click.as_mut()
            && !planes.is_some_and(|planes| sounding.render(gain, click, planes))
        {
            self.click = None;
        }
    }

    fn render(
        &mut self,
        beats: Option<(SessionAnchor, f32)>,
        start: SessionFrame,
        planes: Option<&Planes<'_>>,
        gain: &mut [f32],
        click: &mut [f32],
    ) -> bool {
        let sounding = self.sounding();
        let mut cursor = 0;
        let mut started = false;
        if let Some((anchor, level)) = beats {
            let first = i64::from(start);
            let continues = self
                .reached
                .is_some_and(|reached| anchor.frame_at(reached).is_ok_and(|frame| frame == start));
            let owed = self.owed.filter(|_| continues);
            let mut ordinal = owed.or_else(|| {
                anchor
                    .beat_at(start)
                    .ok()
                    .and_then(|beat| f64::from(beat).floor().to_i64())
            });
            while let Some(beat) = ordinal {
                let Some(offset) = beat
                    .to_f64()
                    .and_then(|whole| SessionBeat::new(whole).ok())
                    .and_then(|whole| anchor.frame_at(whole).ok())
                    .and_then(|frame| i64::from(frame).checked_sub(first))
                else {
                    break;
                };
                let offset = match usize::try_from(offset) {
                    Ok(offset) => offset,
                    Err(_) if owed.is_some() => 0,
                    Err(_) => {
                        ordinal = beat.checked_add(1);
                        continue;
                    }
                };
                if offset >= gain.len() {
                    break;
                }
                ordinal = beat.checked_add(1);
                let (Some(gain_run), Some(click_run)) =
                    (gain.get_mut(cursor..offset), click.get_mut(cursor..offset))
                else {
                    break;
                };
                self.continue_click(gain_run, click_run, planes);
                let from = self
                    .click
                    .zip(planes)
                    .map_or(0.0, |(sounding, planes)| sounding.duck(planes));
                self.click = Some(Click::new(
                    beat.rem_euclid(i64::from(SESSION_BEATS_PER_BAR.get())) == 0,
                    level,
                    from,
                ));
                cursor = offset;
                started = true;
            }
            self.owed = ordinal;
            let end = i64::try_from(gain.len())
                .ok()
                .and_then(|frames| first.checked_add(frames));
            self.reached = end.and_then(|end| anchor.beat_at(SessionFrame::new(end)).ok());
        }
        if let (Some(gain_rest), Some(click_rest)) =
            (gain.get_mut(cursor..), click.get_mut(cursor..))
        {
            self.continue_click(gain_rest, click_rest, planes);
        }
        sounding || started
    }

    /// Move a sounding click from the page at `from` to the page at `to`.
    /// The click continues on the nearest frame of the new rate's grid. A
    /// click with no page at `from` stops.
    fn retune(&mut self, from: Option<NonZeroU32>, to: NonZeroU32) {
        self.click = self.click.take().zip(from).and_then(|(mut click, from)| {
            let ratio = f64::from(to.get()) / f64::from(from.get());
            click.index = (click.index.to_f64()? * ratio).round().to_usize()?;
            Some(click)
        });
    }

    const fn sounding(&self) -> bool {
        self.click.is_some()
    }
}

impl<S> AudioNode for MetronomeNode<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _config: &Self::Configuration,
        cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        MetronomeProcessor::new(
            self.shape,
            self.limiter,
            cx.stream_info.sample_rate,
            self.max_rate,
            &self.pools,
        )
    }

    fn info(&self, _config: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("session_metronome")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::STEREO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

struct MetronomeProcessor<S>
where
    S: Send + Sync + 'static,
{
    metronome: Metronome,
    ceiling: CeilingGlide,
    limiter: LimiterConfig,
    delay: Option<DelayLine>,
    latency: usize,
    unpaid: usize,
    bank: Bank<S>,
    /// Set while the stream rate needs more lookahead than the delay holds
    /// or no click page fits the rate. The limiter silences the mix and
    /// click until a stream fits, while the ceiling still follows the
    /// session.
    muted: bool,
}

impl<S> MetronomeProcessor<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn new(
        shape: Shape,
        limiter: LimiterConfig,
        sample_rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Self, NodeError> {
        let delay = NonZeroUsize::new(limiter.latency_frames(max_rate))
            .map(|frames| {
                DelayLine::new(
                    consts::PAIR,
                    frames.saturating_add(consts::DELAY_CHUNK_FRAMES),
                    pools,
                )
            })
            .transpose()?;
        let mut processor = Self {
            delay,
            ceiling: CeilingGlide::new(limiter.ceiling(), sample_rate),
            metronome: Metronome::default(),
            limiter,
            latency: 0,
            unpaid: 0,
            bank: Bank::try_new(pools, max_rate, shape)?,
            muted: false,
        };
        processor.retune(sample_rate)?;
        Ok(processor)
    }

    fn delay(&mut self, gain: &mut [f32], click: &mut [f32]) {
        let latency = self.latency;
        let Some(delay) = self.delay.as_mut().filter(|_| latency > 0) else {
            return;
        };
        let delayed = gain
            .chunks_mut(consts::DELAY_CHUNK_FRAMES)
            .zip(click.chunks_mut(consts::DELAY_CHUNK_FRAMES))
            .try_for_each(|(gain, click)| {
                let reach = latency.saturating_add(gain.len()).to_f64().unwrap_or(0.0);
                delay.write(&[&*gain, &*click], 0..gain.len())?;
                let tap = delay.tap(reach)?;
                delay.read(0, tap, gain)?;
                delay.read(1, tap, click)
            });
        debug_assert!(
            delayed.is_ok(),
            "two planes and a chunk beyond the longest lookahead fit every read"
        );
    }

    /// Move to `sample_rate`. An unchanged rate keeps its click page.
    ///
    /// # Errors
    ///
    /// Returns an error when the rate exceeds the session maximum or the
    /// click page for the rate cannot be rendered. The processor then stays
    /// muted until a later rate gets a page.
    fn retune(&mut self, sample_rate: NonZeroU32) -> Result<(), CacheError> {
        let previous = self.bank.rate();
        if previous != Some(sample_rate) {
            self.metronome.retune(previous, sample_rate);
        }
        self.ceiling.retune(sample_rate);
        self.ceiling.finish();
        self.latency = self.limiter.latency_frames(sample_rate);
        self.unpaid = 0;
        let prepared = self.delay.as_ref().map_or(0, |delay| {
            delay
                .capacity()
                .get()
                .saturating_sub(consts::DELAY_CHUNK_FRAMES)
        });
        self.muted = self.latency > prepared;
        if let Some(delay) = self.delay.as_mut() {
            let identity = [&consts::IDENTITY_GAIN[..], &consts::IDENTITY_CLICK[..]];
            let chunks = delay.capacity().get().div_ceil(consts::DELAY_CHUNK_FRAMES);
            let filled =
                (0..chunks).try_for_each(|_| delay.write(&identity, 0..consts::DELAY_CHUNK_FRAMES));
            debug_assert!(filled.is_ok(), "a chunk of two planes fits the pair delay");
        }
        let pinned = self.bank.retune(sample_rate);
        self.muted |= pinned.is_err();
        pinned
    }

    fn follow(
        &mut self,
        spans: Option<impl Iterator<Item = (Range<usize>, Span)>>,
        frames: usize,
        mut click: Option<&mut [f32]>,
    ) {
        let Some(spans) = spans else {
            self.glide(0..frames, click);
            return;
        };
        for (range, span) in spans {
            self.ceiling.set(span.settings().limiter_ceiling());
            self.glide(range, click.as_deref_mut());
        }
    }

    fn glide(&mut self, range: Range<usize>, click: Option<&mut [f32]>) {
        match click.and_then(|click| click.get_mut(range.clone())) {
            Some(click) => match self.ceiling.settled() {
                Some(ceiling) => click.iter_mut().for_each(|sample| *sample *= ceiling),
                None => click
                    .iter_mut()
                    .for_each(|sample| *sample *= self.ceiling.step()),
            },
            None => {
                for _ in range {
                    if self.ceiling.settled().is_some() {
                        break;
                    }
                    self.ceiling.step();
                }
            }
        }
    }
}

fn lay(mix: &mut [f32], gain: &[f32], click: &[f32]) {
    for ((sample, gain), click) in mix.iter_mut().zip(gain).zip(click) {
        *sample = sample.mul_add(*gain, *click);
    }
}

impl<S> AudioNodeProcessor for MetronomeProcessor<S>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn new_stream(&mut self, stream_info: &StreamInfo, _context: &mut ProcStreamCtx) {
        let _ = self.retune(stream_info.sample_rate);
    }

    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let frames = info.frames;
        let spans = applied_spans(&extra.store, frames);
        if self.muted {
            self.follow(spans, frames, None);
            return ProcessStatus::ClearAllOutputs;
        }
        let timed = read_render_context(&extra.store, info).is_ok();
        let beats = |span: Span| {
            let config = span.settings().metronome();
            span.anchor()
                .filter(|_| timed && config.enabled())
                .map(|anchor| (anchor, config.level()))
        };
        if self.unpaid == 0
            && !self.metronome.sounding()
            && !spans
                .clone()
                .is_some_and(|mut spans| spans.any(|(_, span)| beats(span).is_some()))
        {
            self.follow(spans, frames, None);
            return ProcessStatus::Bypass;
        }
        let ([in_left, in_right, ..], [out_left, out_right, ..]) =
            (buffers.inputs, buffers.outputs)
        else {
            return ProcessStatus::Bypass;
        };
        let [gain, click] = extra.scratch_buffers.channels_mut::<2>();
        let (
            Some(in_left),
            Some(in_right),
            Some(out_left),
            Some(out_right),
            Some(gain),
            Some(click),
        ) = (
            in_left.get(..frames),
            in_right.get(..frames),
            out_left.get_mut(..frames),
            out_right.get_mut(..frames),
            gain.get_mut(..frames),
            click.get_mut(..frames),
        )
        else {
            return ProcessStatus::Bypass;
        };
        gain.fill(1.0);
        click.fill(-0.0);
        let start = info.clock_samples.0;
        let ceilings = spans.clone();
        let planes = self.bank.planes();
        let touched = match spans {
            None => {
                self.metronome
                    .render(None, SessionFrame::new(start), planes.as_ref(), gain, click)
            }
            Some(spans) => {
                let mut touched = false;
                for (range, span) in spans {
                    let from = i64::try_from(range.start)
                        .ok()
                        .and_then(|offset| start.checked_add(offset));
                    if let (Some(from), Some(gain), Some(click)) =
                        (from, gain.get_mut(range.clone()), click.get_mut(range))
                    {
                        touched |= self.metronome.render(
                            beats(span),
                            SessionFrame::new(from),
                            planes.as_ref(),
                            gain,
                            click,
                        );
                    }
                }
                touched
            }
        };
        self.unpaid = if touched {
            self.latency
        } else {
            self.unpaid.saturating_sub(frames)
        };
        self.delay(gain, click);
        self.follow(ceilings, frames, Some(&mut *click));
        out_left.copy_from_slice(in_left);
        out_right.copy_from_slice(in_right);
        lay(out_left, gain, click);
        lay(out_right, gain, click);
        ProcessStatus::OutputsModified
    }
}

#[cfg(test)]
mod tests {
    use core::f32::consts::PI;

    use kithara_config::{CheckedConfig, LiveConfig};
    use kithara_effects::{Ceiling, LookaheadMs};
    use kithara_fixture_media::reconstruction::reconstructed_peak;
    use kithara_test_utils::bufpool::{TestPools, pools};

    use super::*;
    use crate::{
        rt::spans::test_helpers::{empty_proc_extra, proc_info_at, settings_store},
        settings::HostSettingsChange,
    };

    fn rate() -> NonZeroU32 {
        NonZeroU32::new(44_100).expect("test rate")
    }

    fn ceiling() -> f32 {
        f32::from(LimiterConfig::default().ceiling())
    }

    fn config(level: f32, duck: f32) -> MetronomeConfig {
        MetronomeConfig::builder().level(level).duck(duck).build()
    }

    fn bank(shape: Shape) -> Bank<TestPools> {
        let mut bank = Bank::try_new(&pools(), rate(), shape).expect("click cache");
        bank.retune(rate()).expect("click page");
        bank
    }

    fn click_planes(bank: &Bank<TestPools>) -> Planes<'_> {
        bank.planes().expect("pinned planes")
    }

    fn planted(frame: usize, operand: usize) -> f64 {
        let frame = frame.to_f64().expect("frame");
        let operand = operand.to_f64().expect("operand");
        (operand + 1.0) / (frame + 3.0)
    }

    fn reference(
        downbeat: bool,
        level: f32,
        shape: Shape,
        from: f64,
        gain: &mut [f32],
        click: &mut [f32],
    ) {
        let sample_rate = f64::from(rate().get());
        let envelope = Envelope::new(shape, sample_rate);
        let frames = envelope.frames();
        let peak = f64::from(level);
        let (hz, peak) = if downbeat {
            (consts::DOWNBEAT_HZ, peak)
        } else {
            (consts::BEAT_HZ, peak * consts::BEAT_RATIO)
        };
        let cycles_per_frame = hz / sample_rate;
        let mut elapsed = 0.0;
        for (gain, click) in gain.iter_mut().zip(click) {
            if elapsed >= frames {
                break;
            }
            let phase = (elapsed * cycles_per_frame).fract();
            let (tone, duck) = envelope.at(elapsed, from);
            elapsed += 1.0;
            *gain = (1.0 - shape.depth * duck).to_f32().unwrap_or_default();
            *click = (peak * (TAU * phase).sin() * tone)
                .to_f32()
                .unwrap_or_default();
        }
    }

    fn laid<R>(
        left: &mut [f32],
        right: &mut [f32],
        ceiling: f32,
        render: impl FnOnce(&mut [f32], &mut [f32]) -> R,
    ) -> R {
        let mut gain = vec![1.0; left.len()];
        let mut click = vec![-0.0; left.len()];
        let rendered = render(&mut gain, &mut click);
        for sample in &mut click {
            *sample *= ceiling;
        }
        lay(left, &gain, &click);
        lay(right, &gain, &click);
        rendered
    }

    #[kithara::test]
    fn a_duck_never_lifts_a_ceiling_signal_over_the_ceiling() {
        const CEILING: f32 = 0.25;
        const FRAMES: usize = 8_192;

        for (level, duck) in [(1.0, 1.0), (0.8, 0.8)] {
            let shape = Shape::new(config(level, duck));
            let bank = bank(shape);
            for from in [0.0, 0.5] {
                for downbeat in [true, false] {
                    for mix in [CEILING, -CEILING] {
                        let mut left = [mix; FRAMES];
                        let mut right = [mix; FRAMES];
                        let planes = click_planes(&bank);
                        laid(&mut left, &mut right, CEILING, |gain, click| {
                            Click::new(downbeat, level, from).render(gain, click, &planes)
                        });
                        let bound = CEILING * (1.0 + 4.0 * f32::EPSILON);
                        assert!(
                            left.iter()
                                .chain(&right)
                                .all(|sample| sample.abs() <= bound),
                            "a click at {level} ducking {duck} from {from} over a {mix} mix stays under the ceiling"
                        );
                        assert!(
                            left.iter().any(|sample| *sample != mix),
                            "the click sounds over the mix"
                        );
                    }
                }
            }
        }
    }

    #[kithara::test(timeout(Long))]
    fn a_click_holds_the_true_peak_to_the_documented_bound() {
        const DOCUMENTED_OVER_DB: f32 = 0.001;
        const ONSET: usize = 1_024;
        let held = kithara_test_fixtures::portable::host_metronome_held().to_vec();
        let tone = kithara_test_fixtures::portable::host_metronome_tone().to_vec();
        let sharpest = MetronomeConfig::builder()
            .decay(Duration::from_millis(8))
            .hold(Duration::ZERO)
            .release(Duration::from_millis(8))
            .build();
        for (mix, config) in [
            (vec![0.0; held.len()], MetronomeConfig::default()),
            (held.clone(), MetronomeConfig::default()),
            (held.clone(), config(0.5, 0.5)),
            (tone, MetronomeConfig::default()),
            (held, sharpest),
        ] {
            let shape = Shape::new(config);
            let bank = bank(shape);
            for downbeat in [true, false] {
                let mut left = mix.clone();
                let mut right = mix.clone();
                let planes = click_planes(&bank);
                laid(
                    left.get_mut(ONSET..).expect("onset inside the mix"),
                    right.get_mut(ONSET..).expect("onset inside the mix"),
                    ceiling(),
                    |gain, click| {
                        Click::new(downbeat, config.level(), 0.0).render(gain, click, &planes)
                    },
                );
                let peak = reconstructed_peak(&left);
                let over_db = 20.0 * (peak / ceiling()).log10();
                assert!(
                    over_db <= DOCUMENTED_OVER_DB,
                    "a click from {config:?} reconstructs to {peak}, {over_db} dB over the ceiling"
                );
            }
        }
    }

    #[kithara::test]
    fn a_materialized_click_matches_per_frame_synthesis_bit_for_bit() {
        const FRAMES: usize = 8_192;
        for level in [0.05, 0.5, 1.0] {
            for shape in [
                Shape::new(MetronomeConfig::default()),
                Shape::new(config(level, 0.5)),
            ] {
                let bank = bank(shape);
                for downbeat in [true, false] {
                    let planes = click_planes(&bank);
                    let (mut gain, mut click) = (vec![1.0; FRAMES], vec![-0.0; FRAMES]);
                    Click::new(downbeat, level, 0.0).render(&mut gain, &mut click, &planes);
                    let (mut expected_gain, mut expected_click) =
                        (vec![1.0; FRAMES], vec![-0.0; FRAMES]);
                    reference(
                        downbeat,
                        level,
                        shape,
                        0.0,
                        &mut expected_gain,
                        &mut expected_click,
                    );
                    let bits = |samples: &[f32], expected: &[f32]| {
                        samples
                            .iter()
                            .zip(expected)
                            .all(|(sample, expected)| sample.to_bits() == expected.to_bits())
                    };
                    assert!(
                        bits(&gain, &expected_gain),
                        "a {downbeat} click at {level} ducks exactly as per-frame synthesis does"
                    );
                    assert!(
                        bits(&click, &expected_click),
                        "a {downbeat} click at {level} sounds exactly as per-frame synthesis does"
                    );
                }
            }
        }
    }

    #[kithara::test]
    fn a_duck_handoff_matches_per_frame_synthesis_bit_for_bit() {
        const FRAMES: usize = 8_192;
        for from in [0.0, 0.125, 0.5, 1.0] {
            let shape = Shape::new(MetronomeConfig::default());
            let bank = bank(shape);
            for downbeat in [true, false] {
                let planes = click_planes(&bank);
                let (mut gain, mut click) = (vec![1.0; FRAMES], vec![-0.0; FRAMES]);
                Click::new(downbeat, consts::DEFAULT_LEVEL, from)
                    .render(&mut gain, &mut click, &planes);
                let (mut expected_gain, mut expected_click) =
                    (vec![1.0; FRAMES], vec![-0.0; FRAMES]);
                reference(
                    downbeat,
                    consts::DEFAULT_LEVEL,
                    shape,
                    from,
                    &mut expected_gain,
                    &mut expected_click,
                );
                assert!(
                    gain.iter()
                        .zip(&expected_gain)
                        .all(|(gain, expected)| gain.to_bits() == expected.to_bits()),
                    "a click taking the duck over from {from} ducks exactly as synthesis does"
                );
                assert!(
                    click
                        .iter()
                        .zip(&expected_click)
                        .all(|(click, expected)| click.to_bits() == expected.to_bits()),
                    "a click taking the duck over from {from} sounds exactly as synthesis does"
                );
            }
        }
    }

    #[kithara::test]
    fn a_callback_builds_every_frame_from_the_pinned_operands() {
        const LEVEL: f32 = 0.5;
        let shape = Shape::new(config(LEVEL, 0.5));
        let mut bank = Bank::try_new(&pools(), rate(), shape).expect("click cache");
        let mut producer = |frame: usize, channel: usize| {
            split(planted(frame, channel / consts::PLANE_PARTS))
                .get(channel % consts::PLANE_PARTS)
                .copied()
                .ok_or(CacheError::Configuration)
        };
        bank.publish(rate(), &mut producer).expect("planted page");
        let planes = click_planes(&bank);
        let (mut gain, mut click) = (vec![1.0; planes.frames], vec![-0.0; planes.frames]);
        Metronome::default().render(
            Some((transport(0, 0.0), LEVEL)),
            SessionFrame::new(22_050),
            Some(&planes),
            &mut gain,
            &mut click,
        );
        let peak = f64::from(LEVEL) * consts::BEAT_RATIO;
        for (index, (gain, click)) in gain.iter().zip(&click).enumerate() {
            let tone = planted(index, 2);
            let duck = if index < planes.attack {
                0.0_f64.mul_add(1.0 - tone, tone)
            } else {
                planted(index, 3)
            };
            let expected_gain = (1.0 - shape.depth * duck).to_f32().unwrap_or_default();
            let expected_click = (peak * planted(index, 0) * tone)
                .to_f32()
                .unwrap_or_default();
            assert_eq!(
                gain.to_bits(),
                expected_gain.to_bits(),
                "frame {index} ducks by the pinned operands"
            );
            assert_eq!(
                click.to_bits(),
                expected_click.to_bits(),
                "frame {index} sounds from the pinned operands"
            );
        }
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
    fn a_rate_past_the_session_maximum_holds_no_page_until_one_fits() {
        let prepared = rate();
        let mut processor = MetronomeProcessor::new(
            Shape::new(MetronomeConfig::default()),
            LimiterConfig::default(),
            prepared,
            prepared,
            &pools(),
        )
        .expect("metronome processor");
        assert!(!processor.muted, "the prepared rate sounds");
        assert!(
            processor.bank.planes().is_some(),
            "the prepared rate holds a click page"
        );
        for hz in [48_000, 96_000] {
            let refused = processor.retune(NonZeroU32::new(hz).expect("restart rate"));
            assert_eq!(
                refused,
                Err(CacheError::Configuration),
                "{hz} Hz exceeds the session maximum"
            );
            assert!(processor.muted, "{hz} Hz mutes the metronome");
            assert!(
                processor.bank.planes().is_none(),
                "{hz} Hz holds no click page"
            );
        }
        processor
            .retune(prepared)
            .expect("the prepared rate fits again");
        assert!(!processor.muted, "the prepared rate sounds again");
        assert!(
            processor.bank.planes().is_some(),
            "the prepared rate renders its page again"
        );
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
    fn a_restart_moves_a_sounding_click_to_the_nearest_frame_of_the_new_rate() {
        let sounding = Click {
            index: 100,
            ..Click::new(true, consts::DEFAULT_LEVEL, 0.0)
        };
        let mut metronome = Metronome {
            click: Some(sounding),
            ..Metronome::default()
        };
        metronome.retune(Some(rate()), NonZeroU32::new(48_000).expect("restart rate"));
        assert_eq!(metronome.click.map(|click| click.index), Some(109));
        metronome.retune(None, rate());
        assert!(
            metronome.click.is_none(),
            "a click with no page to continue on stops"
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

    fn transport(frame: i64, beat: f64) -> SessionAnchor {
        const BEATS_PER_SECOND: f64 = 2.0;
        SessionAnchor::new(
            SessionFrame::new(frame),
            SessionBeat::new(beat).expect("finite beat"),
            BEATS_PER_SECOND,
            rate(),
        )
        .expect("a positive tempo")
    }

    fn past_beat_one(metronome: &mut Metronome, planes: &Planes<'_>) -> i64 {
        const LEAD: i64 = 256;
        const FRAMES: usize = 8_192;
        let beat_one = 22_050;
        let start = beat_one - LEAD;
        let mut left = [0.0; FRAMES];
        let mut right = [0.0; FRAMES];
        laid(&mut left, &mut right, ceiling(), |gain, click| {
            metronome.render(
                Some((transport(0, 0.0), consts::DEFAULT_LEVEL)),
                SessionFrame::new(start),
                Some(planes),
                gain,
                click,
            )
        });
        assert!(
            left.iter().any(|sample| *sample != 0.0) && !metronome.sounding(),
            "beat 1 clicks and its duck ends inside the block"
        );
        start + i64::try_from(FRAMES).expect("block length")
    }

    #[kithara::test]
    fn a_seek_forward_clicks_none_of_the_beats_it_jumps_over() {
        const TARGET: f64 = 40.25;
        let shape = Shape::new(MetronomeConfig::default());
        let bank = bank(shape);
        let planes = click_planes(&bank);
        let mut metronome = Metronome::default();
        let seek = past_beat_one(&mut metronome, &planes);

        let mut left = [0.0; 1_024];
        let mut right = [0.0; 1_024];
        let touched = laid(&mut left, &mut right, ceiling(), |gain, click| {
            metronome.render(
                Some((transport(seek, TARGET), consts::DEFAULT_LEVEL)),
                SessionFrame::new(seek),
                Some(&planes),
                gain,
                click,
            )
        });

        assert!(
            !touched && left.iter().chain(&right).all(|sample| *sample == 0.0),
            "no beat lies between the seek target and the block's end"
        );
    }

    #[kithara::test]
    fn a_seek_backward_clicks_the_beats_it_plays_again() {
        const TARGET: f64 = 0.99;
        let shape = Shape::new(MetronomeConfig::default());
        let bank = bank(shape);
        let planes = click_planes(&bank);
        let mut metronome = Metronome::default();
        let seek = past_beat_one(&mut metronome, &planes);
        let anchor = transport(seek, TARGET);
        let beat_one = anchor
            .frame_at(SessionBeat::new(1.0).expect("whole beat"))
            .expect("beat 1 after the seek");
        let offset = usize::try_from(i64::from(beat_one) - seek).expect("beat 1 inside the block");

        let mut left = [0.0; 1_024];
        let mut right = [0.0; 1_024];
        laid(&mut left, &mut right, ceiling(), |gain, click| {
            metronome.render(
                Some((anchor, consts::DEFAULT_LEVEL)),
                SessionFrame::new(seek),
                Some(&planes),
                gain,
                click,
            )
        });

        assert_eq!(
            left.iter().position(|sample| *sample != 0.0),
            Some(offset + 1),
            "beat 1 clicks again, rising from its frame after the seek"
        );
    }

    #[kithara::test]
    fn a_click_in_the_release_of_the_last_takes_its_duck_over_without_a_jump() {
        const START: i64 = 21_794;
        const FRAMES: usize = 44_100;
        const TOLERANCE: f32 = 1e-6;
        let config = MetronomeConfig::builder()
            .hold(Duration::ZERO)
            .release(Duration::from_secs(1))
            .build();
        let shape = Shape::new(config);
        let bank = bank(shape);
        let planes = click_planes(&bank);
        let render = |mix: f32| {
            let mut left = vec![mix; FRAMES];
            let mut right = vec![mix; FRAMES];
            laid(&mut left, &mut right, ceiling(), |gain, click| {
                Metronome::default().render(
                    Some((transport(0, 0.0), consts::DEFAULT_LEVEL)),
                    SessionFrame::new(START),
                    Some(&planes),
                    gain,
                    click,
                )
            });
            left
        };
        let loud = render(0.5);
        let soft = render(0.25);

        let gains: Vec<f32> = loud
            .iter()
            .zip(&soft)
            .map(|(loud, soft)| (loud - soft) / 0.25)
            .collect();
        let beat_two = usize::try_from(2 * 22_050 - START).expect("beat 2 inside the block");
        assert!(
            gains.get(beat_two).is_some_and(|gain| *gain < 1.0),
            "beat 2 clicks while the duck of beat 1 is still releasing"
        );
        let max_step = PI / (2.0 * 88.0);
        let jump = gains
            .windows(2)
            .enumerate()
            .find(|(_, pair)| (pair[1] - pair[0]).abs() > max_step + TOLERANCE);
        assert!(
            jump.is_none(),
            "the duck moves no faster than its rise: {jump:?}"
        );
    }

    #[kithara::test]
    fn a_metronome_level_sits_above_zero_and_at_most_one() {
        let refused = |level| {
            matches!(
                MetronomeConfig::builder().level(level).build().validated(),
                Err(PlayError::InvalidParameter { name, .. }) if name == "metronome_level"
            )
        };
        assert!(refused(f32::NAN), "NaN");
        assert!(refused(0.0), "zero");
        assert!(refused(1.01), "over the ceiling");
        assert!(
            MetronomeConfig::builder()
                .level(0.01)
                .build()
                .validated()
                .is_ok(),
            "a quiet click"
        );
        assert!(
            MetronomeConfig::builder()
                .level(1.0)
                .build()
                .validated()
                .is_ok(),
            "a click at the ceiling"
        );
    }

    #[kithara::test]
    fn a_metronome_duck_sits_between_zero_and_one() {
        let duck = |depth| {
            MetronomeConfig::builder()
                .level(0.5)
                .duck(depth)
                .build()
                .validated()
        };
        let refused = |depth| {
            matches!(
                duck(depth),
                Err(PlayError::InvalidParameter { name, .. }) if name == "metronome_duck"
            )
        };
        assert!(refused(f32::NAN), "NaN");
        assert!(refused(-0.01), "a duck that lifts the mix");
        assert!(refused(1.01), "deeper than muting the mix");
        assert!(duck(0.0).is_ok(), "no duck");
        assert!(duck(0.49).is_ok(), "shallower than the level");
        assert!(duck(1.0).is_ok(), "a full duck");
    }

    #[kithara::test]
    fn a_metronome_click_shape_keeps_its_bounds() {
        let refused = |config: Result<MetronomeConfig, PlayError>, parameter: &str| {
            matches!(
                config,
                Err(PlayError::InvalidParameter { name, .. }) if name == parameter
            )
        };
        let decay = |decay| MetronomeConfig::builder().decay(decay).build().validated();
        let hold = |hold| MetronomeConfig::builder().hold(hold).build().validated();
        let release = |release| {
            MetronomeConfig::builder()
                .release(release)
                .build()
                .validated()
        };
        let millis = Duration::from_millis;
        assert!(refused(decay(millis(7)), "metronome_decay"), "decay 7 ms");
        assert!(decay(millis(8)).is_ok(), "decay 8 ms");
        assert!(decay(millis(50)).is_ok(), "decay 50 ms");
        assert!(refused(decay(millis(51)), "metronome_decay"), "decay 51 ms");
        assert!(hold(Duration::ZERO).is_ok(), "no hold");
        assert!(hold(millis(1_000)).is_ok(), "hold 1 s");
        assert!(
            refused(hold(millis(1_001)), "metronome_hold"),
            "hold 1.001 s"
        );
        assert!(
            refused(release(millis(7)), "metronome_release"),
            "release 7 ms"
        );
        assert!(release(millis(8)).is_ok(), "release 8 ms");
        assert!(release(millis(1_000)).is_ok(), "release 1 s");
        assert!(
            refused(release(millis(1_001)), "metronome_release"),
            "release 1.001 s"
        );
    }

    #[kithara::test]
    fn a_metronome_level_change_passes_only_a_level_in_its_bounds() {
        let base = config(0.5, 0.5);
        for level in [f32::NAN, 0.0, 1.01] {
            let refused = MetronomeConfig::check(MetronomeConfigChange::Level(level));
            assert!(
                matches!(
                    &refused,
                    Err(PlayError::InvalidParameter { name, .. }) if name == "metronome_level"
                ),
                "a level of {level} is refused: {refused:?}"
            );
        }
        for level in [0.25, 0.5, 1.0] {
            let mut updated = base;
            let change = MetronomeConfig::check(MetronomeConfigChange::Level(level))
                .expect("a level in its bounds");
            updated.apply_change(change);
            assert_eq!(
                updated,
                MetronomeConfig { level, ..base },
                "a new level keeps the duck and the click's shape"
            );
        }
    }

    #[kithara::test]
    fn a_ceiling_set_while_silent_holds_from_the_next_stream_that_fits() {
        let prepared = NonZeroU32::new(48_000).expect("rate");
        let limiter = LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(0.25).expect("lookahead"))
            .build();
        let mut processor = MetronomeProcessor::new(
            Shape::new(config(0.5, 0.5)),
            limiter,
            prepared,
            prepared,
            &pools(),
        )
        .expect("delay storage and click page");
        let _ = processor.retune(NonZeroU32::new(96_000).expect("rate"));
        let low = Ceiling::try_from(0.25).expect("ceiling");
        let info = proc_info_at(0);
        let mut extra = empty_proc_extra(settings_store(&[(
            0,
            HostSettingsChange::LimiterCeiling(low),
        )]));
        let silence = vec![0.0; info.frames];
        let (mut left, mut right) = (silence.clone(), silence.clone());
        let status = processor.process(
            &info,
            ProcBuffers {
                inputs: &[&silence, &silence],
                outputs: &mut [&mut left, &mut right],
            },
            &mut extra,
        );
        assert_eq!(status, ProcessStatus::ClearAllOutputs);

        let _ = processor.retune(prepared);

        assert_eq!(
            processor.ceiling.settled(),
            Some(f32::from(low)),
            "the stream that fits starts at the ceiling set while silent"
        );
    }
}
