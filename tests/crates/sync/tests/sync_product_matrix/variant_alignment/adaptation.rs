use std::{collections::HashSet, num::NonZeroU64};

use kithara::{
    abr::{AbrEvent, AbrReason, BandwidthSource, VariantIndex},
    download::{DownloaderEvent, RequestId, RequestMethod, RequestPriority},
    events::{Envelope, EventBus, EventReceiver, TryRecvError},
    platform::time::Duration,
};
use kithara_integration_tests::{event::TestEvent, kithara};
use num_traits::ToPrimitive;

use super::ladder::{SAMPLE_BYTES, THROTTLE_MS, THROTTLED_MEDIA};

/// ABR and download topics share the deck's sequence counter.
#[derive(Default)]
pub(super) struct Trace(Vec<Envelope<TestEvent>>);

impl Trace {
    pub(super) fn drain(&mut self, events: &mut EventReceiver<TestEvent>) {
        loop {
            match events.try_recv() {
                Ok(envelope) => {
                    if matches!(envelope.event, TestEvent::Abr(_) | TestEvent::Downloader(_)) {
                        self.0.push(envelope);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(error) => {
                    panic!("incomplete Auto events: {error:?}; suspected owner=kithara-abr")
                }
            }
        }
    }

    /// Requires a fast promotion to FLAC and a measured demotion after a slow media GET.
    pub(super) fn downshift(&mut self, initial: usize, threshold: u64) -> Option<usize> {
        self.0.sort_unstable_by_key(|event| event.meta.seq);
        let mut requests = HashSet::new();
        let mut estimate = None;
        let mut promoted = false;
        let mut sample: Option<(u64, Option<u64>)> = None;
        let mut slow = false;
        let mut target = None;
        for envelope in &self.0 {
            match &envelope.event {
                TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                    request_id,
                    url,
                    method: RequestMethod::Get,
                    ..
                }) if url.path().ends_with(THROTTLED_MEDIA) => {
                    requests.insert(*request_id);
                }
                TestEvent::Downloader(DownloaderEvent::RequestCompleted {
                    request_id,
                    duration,
                    bytes_transferred,
                    bandwidth_bps,
                }) if requests.remove(request_id)
                    && *duration >= Duration::from_millis(THROTTLE_MS)
                    && *bandwidth_bps < threshold
                    && bytes_transferred.to_usize()? >= SAMPLE_BYTES =>
                {
                    let rate = bytes_transferred.to_f64()? / duration.as_secs_f64();
                    slow |= matches!(
                        sample,
                        Some((bits, Some(bps))) if bits == rate.to_bits() && bps < threshold
                    );
                }
                TestEvent::Abr(AbrEvent::ThroughputSample {
                    source: BandwidthSource::Network,
                    bytes_per_second,
                }) if promoted && target.is_none() => {
                    sample = Some((bytes_per_second.to_bits(), None));
                }
                TestEvent::Abr(AbrEvent::BandwidthEstimate { bps }) => {
                    estimate = Some(*bps);
                    if let Some((_, post_estimate)) = &mut sample {
                        *post_estimate = Some(*bps);
                    }
                }
                TestEvent::Abr(AbrEvent::MaxBandwidthCapChanged { .. }) => return None,
                TestEvent::Abr(AbrEvent::VariantApplied { from, to, reason }) if from != to => {
                    match reason {
                        AbrReason::UpSwitch
                            if from.get() == initial && to.get() == 0 && estimate? >= threshold =>
                        {
                            promoted = true;
                        }
                        AbrReason::DownSwitch | AbrReason::UrgentDownSwitch
                            if promoted && from.get() == 0 && estimate? < threshold =>
                        {
                            target = Some(to.get());
                        }
                        _ if target.is_none() => return None,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        target.filter(|_| slow)
    }
}

#[kithara::test(native)]
fn auto_requires_a_measured_media_transfer_without_a_cap() {
    let bus = EventBus::new(16);
    let mut events = bus.subscribe::<TestEvent>();
    let request_id = RequestId::new(NonZeroU64::MIN);
    let low = VariantIndex::new(1);
    let high = VariantIndex::new(0);
    bus.publish(AbrEvent::BandwidthEstimate { bps: 2_000_000 });
    bus.publish(AbrEvent::VariantApplied {
        from: low,
        to: high,
        reason: AbrReason::UpSwitch,
    });
    bus.publish(DownloaderEvent::RequestEnqueued {
        request_id,
        url: format!("https://example.invalid/{THROTTLED_MEDIA}")
            .parse()
            .expect("valid media URL"),
        method: RequestMethod::Get,
        priority: RequestPriority::Low,
    });
    bus.publish(AbrEvent::ThroughputSample {
        source: BandwidthSource::Network,
        bytes_per_second: 32_768.0,
    });
    bus.publish(AbrEvent::BandwidthEstimate { bps: 400_000 });
    bus.publish(AbrEvent::VariantApplied {
        from: high,
        to: low,
        reason: AbrReason::DownSwitch,
    });
    let mut trace = Trace::default();
    trace.drain(&mut events);
    assert_eq!(trace.downshift(1, 768_000), None);
    bus.publish(DownloaderEvent::RequestCompleted {
        request_id,
        bytes_transferred: 16_384,
        duration: Duration::from_millis(500),
        bandwidth_bps: 262_144,
    });
    trace.drain(&mut events);
    assert_eq!(trace.downshift(1, 768_000), Some(1));
    bus.publish(AbrEvent::MaxBandwidthCapChanged { cap: Some(64_000) });
    trace.drain(&mut events);
    assert_eq!(trace.downshift(1, 768_000), None);
}

#[kithara::test(native)]
fn downshift_survives_an_interleaved_sample_before_variant_applied() {
    let bus = EventBus::new(16);
    let mut events = bus.subscribe::<TestEvent>();
    let request_id = RequestId::new(NonZeroU64::MIN);
    let low = VariantIndex::new(1);
    let high = VariantIndex::new(0);
    bus.publish(AbrEvent::BandwidthEstimate { bps: 2_000_000 });
    bus.publish(AbrEvent::VariantApplied {
        from: low,
        to: high,
        reason: AbrReason::UpSwitch,
    });
    bus.publish(DownloaderEvent::RequestEnqueued {
        request_id,
        url: format!("https://example.invalid/{THROTTLED_MEDIA}")
            .parse()
            .expect("valid media URL"),
        method: RequestMethod::Get,
        priority: RequestPriority::Low,
    });
    bus.publish(AbrEvent::ThroughputSample {
        source: BandwidthSource::Network,
        bytes_per_second: 32_768.0,
    });
    bus.publish(AbrEvent::BandwidthEstimate { bps: 400_000 });
    bus.publish(DownloaderEvent::RequestCompleted {
        request_id,
        bytes_transferred: 16_384,
        duration: Duration::from_millis(500),
        bandwidth_bps: 262_144,
    });
    bus.publish(AbrEvent::ThroughputSample {
        source: BandwidthSource::Network,
        bytes_per_second: 1_000_000.0,
    });
    bus.publish(AbrEvent::VariantApplied {
        from: high,
        to: low,
        reason: AbrReason::DownSwitch,
    });
    bus.publish(AbrEvent::BandwidthEstimate { bps: 400_000 });
    let mut trace = Trace::default();
    trace.drain(&mut events);
    assert_eq!(trace.downshift(1, 768_000), Some(1));
}
