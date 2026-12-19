use kithara_platform::{sync::Mutex, time::Duration};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::BandwidthSource;

#[derive(Clone, Debug)]
struct Ewma {
    alpha: f64,
    last_estimate: f64,
    total_weight: f64,
}

impl Ewma {
    const HALF_LIFE_BASE: f64 = 0.5;
    const MIN_HALF_LIFE_SECS: f64 = 0.001;
    const MIN_ZERO_FACTOR: f64 = 1e-6;

    fn new(half_life_secs: f64) -> Self {
        Self {
            alpha: f64::exp(
                Self::HALF_LIFE_BASE.ln() / half_life_secs.max(Self::MIN_HALF_LIFE_SECS),
            ),
            last_estimate: 0.0,
            total_weight: 0.0,
        }
    }

    fn add_sample(&mut self, weight: f64, val: f64) {
        let adj_alpha = self.alpha.powf(weight.max(0.0));
        self.last_estimate = val.mul_add(1.0 - adj_alpha, adj_alpha * self.last_estimate);
        self.total_weight += weight.max(0.0);
    }

    fn estimate(&self) -> f64 {
        if self.total_weight <= 0.0 {
            0.0
        } else {
            let zero_factor = 1.0 - self.alpha.powf(self.total_weight);
            self.last_estimate / zero_factor.max(Self::MIN_ZERO_FACTOR)
        }
    }
}

/// Trait for throughput estimation strategies.
///
/// Uses interior mutability so that the controller can hold an
/// `Arc<dyn Estimator>` and share it across tick invocations.
#[kithara::mock(api = EstimatorMock)]
pub trait Estimator: Send + Sync {
    /// Current bandwidth estimate in bits per second. `None` while no
    /// samples have been absorbed yet.
    fn estimate_bps(&self) -> Option<u64>;

    /// Absorb a raw bandwidth sample. `duration` is the elapsed wall-clock
    /// time spent on the fetch (not the media duration of the payload).
    fn push_sample(&self, bytes: u64, duration: Duration, source: BandwidthSource);

    /// Seed an initial throughput estimate before any real samples land.
    /// Treated as a transient prior - real EWMA samples replace it through
    /// the `min(fast, slow)` consensus once they accumulate weight.
    fn seed_initial_bps(&self, bps: u64);
}

/// Default EWMA-based throughput estimator shared across peers.
pub struct ThroughputEstimator {
    inner: Mutex<ThroughputInner>,
}

struct ThroughputInner {
    fast_ewma: Ewma,
    slow_ewma: Ewma,
    initial_bps: f64,
    bytes_sampled: u64,
}

impl ThroughputEstimator {
    const BITS_PER_BYTE_MS: f64 = 8000.0;
    const CACHE_INITIAL_BPS: f64 = 100_000_000.0;
    const FAST_HALF_LIFE_SECS: f64 = 2.0;
    const MIN_CHUNK_BYTES: u64 = 16_000;
    const MIN_DURATION_MS: f64 = 0.5;
    const MS_PER_SEC: f64 = 1000.0;
    const SLOW_HALF_LIFE_SECS: f64 = 10.0;

    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl Default for ThroughputEstimator {
    fn default() -> Self {
        Self {
            inner: Mutex::new(ThroughputInner {
                fast_ewma: Ewma::new(Self::FAST_HALF_LIFE_SECS),
                slow_ewma: Ewma::new(Self::SLOW_HALF_LIFE_SECS),
                initial_bps: 0.0,
                bytes_sampled: 0,
            }),
        }
    }
}

impl Estimator for ThroughputEstimator {
    fn estimate_bps(&self) -> Option<u64> {
        let inner = self.inner.lock();
        let est = inner.fast_ewma.estimate().min(inner.slow_ewma.estimate());

        if est > 0.0 {
            est.round().to_u64().or(Some(0))
        } else if inner.initial_bps > 0.0 {
            inner.initial_bps.round().to_u64().or(Some(0))
        } else {
            None
        }
    }

    fn push_sample(&self, bytes: u64, duration: Duration, source: BandwidthSource) {
        let mut inner = self.inner.lock();

        if matches!(source, BandwidthSource::Cache) {
            inner.initial_bps = Self::CACHE_INITIAL_BPS;
            return;
        }

        if bytes < Self::MIN_CHUNK_BYTES {
            return;
        }

        let dur_ms = (duration.as_secs_f64() * Self::MS_PER_SEC).max(Self::MIN_DURATION_MS);
        let bps = bytes.to_f64().unwrap_or(0.0) * Self::BITS_PER_BYTE_MS / dur_ms;
        let weight_secs = dur_ms / Self::MS_PER_SEC;

        inner.fast_ewma.add_sample(weight_secs, bps);
        inner.slow_ewma.add_sample(weight_secs, bps);
        inner.bytes_sampled = inner.bytes_sampled.saturating_add(bytes);
    }

    fn seed_initial_bps(&self, bps: u64) {
        let mut inner = self.inner.lock();
        inner.initial_bps = bps.to_f64().unwrap_or(0.0);
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::BandwidthSource;

    #[kithara::test]
    fn cache_hit_sets_high_initial_bps() {
        let est = ThroughputEstimator::new();
        assert_eq!(est.estimate_bps(), None);

        est.push_sample(1000, Duration::from_millis(100), BandwidthSource::Cache);
        assert_eq!(est.estimate_bps(), Some(100_000_000));
    }

    #[kithara::test(wasm)]
    #[case(vec![(500_000, 1000)], 3_500_000)]
    #[case(vec![(500_000, 1000), (500_000, 1000)], 3_800_000)]
    #[case(vec![(1_000_000, 1000), (1_000_000, 1000), (1_000_000, 1000)], 7_500_000)]
    fn ewma_estimation(#[case] samples: Vec<(u64, u64)>, #[case] expected_min_bps: u64) {
        let est = ThroughputEstimator::new();
        for (bytes, duration_ms) in samples {
            est.push_sample(
                bytes,
                Duration::from_millis(duration_ms),
                BandwidthSource::Network,
            );
        }
        let estimate = est.estimate_bps();
        assert!(estimate.is_some());
        assert!(estimate.unwrap_or(0) >= expected_min_bps);
    }

    #[kithara::test]
    fn ewma_normalizes_weighted_samples() {
        let mut ewma = Ewma::new(2.0);
        ewma.add_sample(1.0, 8_000_000.0);
        ewma.add_sample(1.0, 16_000_000.0);
        ewma.add_sample(2.0, 4_000_000.0);

        assert!((ewma.estimate() - 6_895_430.500_338_413).abs() < 0.001);
    }

    #[kithara::test]
    fn network_sample_converts_bytes_and_milliseconds_to_bits_per_second() {
        let estimator = ThroughputEstimator::new();
        estimator.push_sample(100_000, Duration::from_secs(1), BandwidthSource::Network);

        assert_eq!(estimator.estimate_bps(), Some(800_000));
    }

    #[kithara::test]
    fn network_sample_uses_its_elapsed_duration() {
        let estimator = ThroughputEstimator::new();
        estimator.push_sample(
            100_000,
            Duration::from_millis(250),
            BandwidthSource::Network,
        );

        assert_eq!(estimator.estimate_bps(), Some(3_200_000));
    }

    #[kithara::test]
    fn initial_seed_is_returned_before_a_network_sample() {
        let estimator = ThroughputEstimator::new();
        estimator.seed_initial_bps(1_234_567);

        assert_eq!(estimator.estimate_bps(), Some(1_234_567));
    }

    #[kithara::test]
    fn elapsed_time_weights_later_network_samples() {
        let estimator = ThroughputEstimator::new();
        estimator.push_sample(1_000_000, Duration::from_secs(1), BandwidthSource::Network);
        estimator.push_sample(4_000_000, Duration::from_secs(2), BandwidthSource::Network);

        assert_eq!(estimator.estimate_bps(), Some(13_515_892));
    }

    #[kithara::test]
    fn min_chunk_size_filtering() {
        let est = ThroughputEstimator::new();
        est.push_sample(10_000, Duration::from_millis(100), BandwidthSource::Network);
        assert_eq!(est.estimate_bps(), None);

        est.push_sample(100_000, Duration::from_secs(1), BandwidthSource::Network);
        assert!(est.estimate_bps().is_some());
    }

    #[kithara::test]
    fn min_chunk_size_is_inclusive() {
        let est = ThroughputEstimator::new();
        est.push_sample(
            ThroughputEstimator::MIN_CHUNK_BYTES,
            Duration::from_secs(1),
            BandwidthSource::Network,
        );

        assert_eq!(est.estimate_bps(), Some(128_000));
    }

    #[kithara::test]
    fn min_duration_clamping() {
        let est = ThroughputEstimator::new();
        est.push_sample(100_000, Duration::from_nanos(1), BandwidthSource::Network);
        let estimate = est.estimate_bps();
        assert!(estimate.is_some());
        assert!(estimate.unwrap_or(0) > 1_000_000);
    }

    #[kithara::test]
    fn no_estimate_without_samples() {
        let est = ThroughputEstimator::new();
        assert_eq!(est.estimate_bps(), None);
    }
}
