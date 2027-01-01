#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::num::NonZeroU32;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use kithara::host::{Host, HostConfig, HostSettings, RealtimeOutput, SamplerError, output_devices};
use kithara::{
    host::{OutputDeviceSelection, SamplerState},
    platform::time::Duration,
    sampler::Outcome,
    signal::FrameCount,
};
use kithara_test_utils::{bufpool::pools, wait_until_blocking};

use super::sampler_host::{hz, live_host, make_sampler, retire, start_voice, stereo_clip};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::sampler_host::{nz, unity_limiter};

#[kithara::test(native, platform = all)]
fn null_route_advances_the_registered_sampler_without_a_device() {
    let rate = hz(48_000);
    let pools = pools();
    let clip = stereo_clip(&pools, rate, 64);
    let mut host = live_host(pools, rate);
    let mut control = host
        .insert_sampler(make_sampler(clip.clip, 1, 1))
        .expect("attach");
    wait_until_blocking(Duration::from_secs(2), "clock", || {
        control.snapshot().is_ok()
    })
    .expect("clock");
    let plan = control.snapshot().expect("clock");
    assert_eq!(plan.state(), SamplerState::Running);
    assert_eq!(plan.applied().sample_rate(), rate);
    assert_eq!(plan.graph_delay().get(), 0);
    let target = plan.interval().start + FrameCount::new(128);
    let bus = control.buses()[0];
    let voice = start_voice(&mut control, &plan, bus, 0.25, None, target);
    let mut applied = 0;
    wait_until_blocking(Duration::from_secs(2), "null receipt", || {
        applied += control
            .receipts()
            .filter(|receipt| {
                matches!(receipt.outcome(), Outcome::Applied { at, .. } if *at == target)
                    && receipt.started(voice).is_some()
            })
            .count();
        applied == 1
    })
    .expect("null receipt");
    let route = host.output_device();
    assert_eq!(route.requested, OutputDeviceSelection::Default);
    assert!(route.active.is_none());
    assert!(!route.fell_back_to_default);
    retire(&mut host, &control);
}

#[kithara::test(native, cfg(any(target_os = "macos", target_os = "linux")))]
#[ignore = "run: just test run -p kithara-host-tests --test host --run-ignored=only -E 'test(=sampler_host_routes::default_device_route_starts_the_sampler_or_reports_no_device)'"]
fn default_device_route_starts_the_sampler_or_reports_no_device() {
    let mut rate = hz(48_000);
    let before = output_devices();
    let host_pools = pools();
    let first = stereo_clip(&host_pools, rate, 64);
    let mut host = Host::new(
        HostConfig::builder(host_pools)
            .output(RealtimeOutput::Device)
            .output_device(OutputDeviceSelection::Default)
            .output_block_frames(NonZeroU32::new(64).expect("block"))
            .settings(HostSettings::builder().sample_rate(rate).build())
            .deck_capacity(nz(64))
            .limiter(unity_limiter())
            .build(),
    )
    .expect("device session");
    let mut control = match host.insert_sampler(make_sampler(first.clip, 1, 1)) {
        Ok(control) => control,
        Err(SamplerError::Geometry(required)) => {
            let region = pools();
            let prepared = stereo_clip(&region, required, 64);
            rate = required;
            host.insert_sampler(make_sampler(prepared.clip, 1, 1))
                .expect("attach at the required rate")
        }
        Err(other) => panic!("unexpected registration refusal: {other}"),
    };
    let ready = wait_until_blocking(Duration::from_secs(2), "device clock", || {
        control.snapshot().is_ok()
    })
    .is_ok();
    let route = host.output_device();
    assert_eq!(route.requested, OutputDeviceSelection::Default);
    assert!(!route.fell_back_to_default);
    if ready {
        let plan = control.snapshot().expect("device clock");
        assert_eq!(plan.state(), SamplerState::Running);
        assert_eq!(plan.applied().sample_rate(), rate);
        assert!(
            route
                .active
                .as_ref()
                .is_some_and(|device| device.is_default),
            "{route:?}"
        );
        let blocks = plan.processed_blocks();
        wait_until_blocking(Duration::from_secs(2), "device blocks", || {
            control
                .snapshot()
                .is_ok_and(|snapshot| snapshot.processed_blocks() > blocks)
        })
        .expect("device blocks");
        retire(&mut host, &control);
    } else {
        assert!(route.active.is_none(), "{route:?}");
        assert!(
            before.iter().all(|device| !device.is_default),
            "a default output exists but the route never started: {route:?}"
        );
        assert!(matches!(
            control.snapshot(),
            Err(SamplerError::Unavailable) | Err(SamplerError::Interrupted)
        ));
    }
}
