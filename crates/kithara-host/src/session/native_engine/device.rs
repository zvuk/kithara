use std::{cmp::Reverse, num::NonZeroU32};

use firewheel::{
    ActivateInfo,
    cpal::{
        CpalConfig,
        cpal::{
            self, BufferSize,
            traits::{DeviceTrait, HostTrait},
        },
    },
    error::ActivateError,
};
use tracing::debug;

use super::{config::cpal_config, stream::NativeStream};
use crate::{
    output_device::ResolvedOutput,
    session::{context::SessionGraph, protocol::StreamStartError},
};

/// The selected device and its supported output format, before graph activation.
pub(in crate::session::native_engine) struct AcquiredOutput {
    pub(super) device: cpal::Device,
    pub(in crate::session::native_engine) config: cpal::StreamConfig,
    pub(super) format: cpal::SampleFormat,
    pub(super) conversion_samples: usize,
    pub(in crate::session::native_engine) info: ActivateInfo,
}

impl AcquiredOutput {
    pub(in crate::session::native_engine) fn new(
        device: cpal::Device,
        request: &CpalConfig,
        max_sample_rate: NonZeroU32,
    ) -> Result<Self, cpal::Error> {
        let default = device.default_output_config()?;
        let supported = device.supported_output_configs()?;
        let selected = select_format(
            default,
            supported,
            request.output.desired_sample_rate,
            max_sample_rate,
        )
        .map_err(|message| {
            cpal::Error::with_message(cpal::ErrorKind::UnsupportedConfig, message)
        })?;
        let mut config = selected.config();
        #[cfg(not(target_os = "ios"))]
        if let Some(frames) = request.output.desired_block_frames
            && let cpal::SupportedBufferSize::Range { min, max } = *selected.buffer_size()
            && (min..=max).contains(&frames)
        {
            config.buffer_size = BufferSize::Fixed(frames);
        }
        let sample_rate = NonZeroU32::new(config.sample_rate).ok_or_else(|| {
            cpal::Error::with_message(
                cpal::ErrorKind::UnsupportedConfig,
                "zero output sample rate",
            )
        })?;
        if config.channels == 0 {
            return Err(cpal::Error::with_message(
                cpal::ErrorKind::UnsupportedConfig,
                "zero output channels",
            ));
        }
        let channels = usize::from(config.channels);
        let conversion_samples = crate::consts::SESSION_OUTPUT_CONVERSION_SAMPLES
            .checked_div(channels)
            .and_then(|frames| frames.checked_mul(channels))
            .ok_or_else(|| {
                cpal::Error::with_message(
                    cpal::ErrorKind::UnsupportedConfig,
                    "output conversion geometry overflow",
                )
            })?;
        let max_block_frames = match config.buffer_size {
            BufferSize::Fixed(frames) => NonZeroU32::new(frames).ok_or_else(|| {
                cpal::Error::with_message(cpal::ErrorKind::UnsupportedConfig, "zero output block")
            })?,
            BufferSize::Default => crate::consts::SESSION_OUTPUT_MAX_BLOCK_FRAMES,
        };
        Ok(Self {
            info: ActivateInfo {
                sample_rate,
                max_block_frames,
                num_stream_in_channels: 0,
                num_stream_out_channels: u32::from(config.channels),
                input_to_output_latency_seconds: 0.0,
            },
            format: selected.sample_format(),
            conversion_samples,
            device,
            config,
        })
    }
}

#[derive(Debug)]
enum StartDeviceError {
    Cpal(cpal::Error),
    Discovery(DiscoveryError),
    Graph(String),
}

/// A failed lookup says nothing about whether the requested device exists, so it must not
/// pass for a confirmed absence and reroute audio to the default device.
#[derive(Debug)]
enum DiscoveryError {
    Enumerate(cpal::Error),
    Identify(cpal::Error),
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Enumerate(error) => write!(f, "output device enumeration failed: {error}"),
            Self::Identify(error) => write!(f, "output device identity is unreadable: {error}"),
        }
    }
}

impl DiscoveryError {
    fn kind(&self) -> cpal::ErrorKind {
        match self {
            Self::Enumerate(error) | Self::Identify(error) => error.kind(),
        }
    }
}

impl StartDeviceError {
    /// Only a device reported missing displaces a pinned selection. An invalidated stream,
    /// which `CoreAudio` reports when the nominal sample rate changes, reopens the same device.
    fn is_device_loss(&self) -> bool {
        matches!(
            self,
            Self::Cpal(error) if error.kind() == cpal::ErrorKind::DeviceNotAvailable
        )
    }
}

/// Only these kinds mean the same route cannot succeed on a later attempt.
fn cpal_start_error(kind: cpal::ErrorKind, message: String) -> StreamStartError {
    if matches!(
        kind,
        cpal::ErrorKind::PermissionDenied
            | cpal::ErrorKind::UnsupportedConfig
            | cpal::ErrorKind::UnsupportedOperation
    ) {
        StreamStartError::terminal(message)
    } else {
        StreamStartError::recoverable(message)
    }
}

impl From<StartDeviceError> for StreamStartError {
    fn from(error: StartDeviceError) -> Self {
        match error {
            StartDeviceError::Cpal(error) => cpal_start_error(error.kind(), error.to_string()),
            StartDeviceError::Discovery(error) => cpal_start_error(error.kind(), error.to_string()),
            StartDeviceError::Graph(message) => Self::recoverable(message),
        }
    }
}

impl From<cpal::Error> for StartDeviceError {
    fn from(error: cpal::Error) -> Self {
        Self::Cpal(error)
    }
}

pub(super) fn start_device(
    ctx: &mut SessionGraph,
    sample_rate: u32,
    max_sample_rate: NonZeroU32,
    output_block_frames: Option<NonZeroU32>,
    route: &mut crate::OutputDeviceSnapshot,
) -> Result<NativeStream, StreamStartError> {
    debug!(sample_rate, "starting cpal stream");
    let host = cpal::default_host();
    let default_id = host
        .default_output_device()
        .and_then(|device| device.id().ok());
    start_discovered_output(
        route,
        || host.output_devices(),
        |device: &cpal::Device| device.id().map(|id| id.to_string()),
        || host.default_output_device(),
        |device| {
            let acquired = AcquiredOutput::new(
                device,
                &cpal_config(sample_rate, output_block_frames),
                max_sample_rate,
            )?;
            let mut active =
                crate::output_device::native::info(&acquired.device, default_id.as_ref());
            if let Some(active) = &mut active {
                active.channels = acquired.config.channels;
            }
            let device = acquired.open()?;
            device
                .reserve_processor()
                .map_err(StartDeviceError::Graph)?;
            ctx.cycle_detected()
                .map_err(|error| StartDeviceError::Graph(error.to_string()))?;
            if ctx.is_active() {
                return Err(StartDeviceError::Graph(
                    ActivateError::AlreadyActive.to_string(),
                ));
            }
            let processor = ctx
                .activate(device.info)
                .map_err(|error| StartDeviceError::Graph(error.to_string()))?;
            let stream = device.start(processor)?;
            Ok((stream, active))
        },
    )
    .map_err(StreamStartError::from)
}

/// The devices a pinned route is resolved against. A route that follows the default, or
/// already fell back to it, needs no inventory. For a pinned route a failed enumeration or
/// an unreadable identity is reported as that failure: it is not evidence the device is gone.
fn output_inventory<D, I>(
    route: &crate::OutputDeviceSnapshot,
    enumerate: impl FnOnce() -> Result<I, cpal::Error>,
    mut identify: impl FnMut(&D) -> Result<String, cpal::Error>,
) -> Result<Vec<(crate::OutputDeviceId, D)>, StartDeviceError>
where
    I: IntoIterator<Item = D>,
{
    if !matches!(route.requested, crate::OutputDeviceSelection::Named(_))
        || route.fell_back_to_default
    {
        return Ok(Vec::new());
    }
    enumerate()
        .map_err(|error| StartDeviceError::Discovery(DiscoveryError::Enumerate(error)))?
        .into_iter()
        .map(|device| {
            let id = identify(&device)
                .map_err(|error| StartDeviceError::Discovery(DiscoveryError::Identify(error)))?;
            Ok((crate::OutputDeviceId::from(id), device))
        })
        .collect()
}

/// Discovers the devices a route resolves against, then resolves, opens, and starts it.
fn start_discovered_output<D, I, T>(
    route: &mut crate::OutputDeviceSnapshot,
    enumerate: impl FnOnce() -> Result<I, cpal::Error>,
    identify: impl FnMut(&D) -> Result<String, cpal::Error>,
    default: impl FnMut() -> Option<D>,
    start: impl FnMut(D) -> Result<(T, Option<crate::OutputDeviceInfo>), StartDeviceError>,
) -> Result<T, StartDeviceError>
where
    I: IntoIterator<Item = D>,
{
    let devices = match output_inventory(route, enumerate, identify) {
        Ok(devices) => devices,
        Err(error) => {
            route.active = None;
            return Err(error);
        }
    };
    start_output(route, devices, default, start)
}

/// Resolves, opens, and starts one route; only a disappearing pinned device retries default once.
fn start_output<D, T>(
    route: &mut crate::OutputDeviceSnapshot,
    devices: impl IntoIterator<Item = (crate::OutputDeviceId, D)>,
    mut default: impl FnMut() -> Option<D>,
    mut start: impl FnMut(D) -> Result<(T, Option<crate::OutputDeviceInfo>), StartDeviceError>,
) -> Result<T, StartDeviceError> {
    route.active = None;
    let Some(resolved) = route.resolve(devices, &mut default) else {
        return Err(StartDeviceError::Cpal(cpal::Error::new(
            cpal::ErrorKind::DeviceNotAvailable,
        )));
    };
    match resolved {
        ResolvedOutput::Fallback(device) => match start(device) {
            Ok((stream, active)) => {
                route.commit_fallback();
                route.active = active;
                Ok(stream)
            }
            Err(error) => {
                route.unavailable();
                Err(error)
            }
        },
        ResolvedOutput::Selected(device) => {
            let named = matches!(&route.requested, crate::OutputDeviceSelection::Named(_));
            match start(device) {
                Ok((stream, active)) => {
                    route.fell_back_to_default = false;
                    route.reroute_reason = None;
                    route.active = active;
                    Ok(stream)
                }
                Err(error) if named && error.is_device_loss() => {
                    let Some(fallback) = default() else {
                        route.unavailable();
                        return Err(StartDeviceError::Cpal(cpal::Error::new(
                            cpal::ErrorKind::DeviceNotAvailable,
                        )));
                    };
                    match start(fallback) {
                        Ok((stream, active)) => {
                            route.commit_fallback();
                            route.active = active;
                            Ok(stream)
                        }
                        Err(fallback_error) => {
                            route.unavailable();
                            Err(fallback_error)
                        }
                    }
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// With the default channels and sample format, prefers the requested rate,
/// then the default config if it fits the maximum, then the closest supported
/// rate within that maximum, the higher of two equally close rates.
/// A narrowband default uses the requested music rate when supported, then
/// 48 kHz or 44.1 kHz, allowing the device's music channel configuration.
fn select_format(
    default: cpal::SupportedStreamConfig,
    configs: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
    requested: Option<u32>,
    maximum: NonZeroU32,
) -> Result<cpal::SupportedStreamConfig, String> {
    let maximum = maximum.get();
    let default_rate = default.sample_rate();
    let configs: Vec<_> = configs.into_iter().collect();
    if default_rate <= 24_000 {
        let requested_music_rate = requested.filter(|rate| *rate > 24_000);
        for rate in requested_music_rate.into_iter().chain([48_000, 44_100]) {
            if rate > maximum {
                continue;
            }
            if let Some(config) = configs
                .iter()
                .filter_map(|config| (*config).try_with_sample_rate(rate))
                .min_by_key(|config| {
                    (
                        config.channels() != default.channels() || config.channels() < 2,
                        config.channels() < 2,
                        config.sample_format() != default.sample_format(),
                    )
                })
            {
                return Ok(config);
            }
        }
    }
    let requested = requested.unwrap_or(default_rate);
    let closest = configs
        .into_iter()
        .filter(|config| {
            config.channels() == default.channels()
                && config.sample_format() == default.sample_format()
        })
        .filter_map(|config| {
            let upper = config.max_sample_rate().min(maximum);
            let rate = requested.max(config.min_sample_rate()).min(upper);
            config.try_with_sample_rate(rate)
        })
        .min_by_key(|config| {
            (
                requested.abs_diff(config.sample_rate()),
                Reverse(config.sample_rate()),
            )
        });

    match closest {
        Some(config) if config.sample_rate() == requested => Ok(config),
        _ if default_rate <= maximum => Ok(default),
        other => other.ok_or_else(|| {
            format!(
                "no output config at or below {maximum} Hz with the default channels and format"
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use ringbuf::{HeapRb, traits::Split};

    use super::*;

    fn default_info() -> crate::OutputDeviceInfo {
        crate::OutputDeviceInfo {
            id: crate::OutputDeviceId::from("system:default".to_owned()),
            name: "Built-in Output".into(),
            is_default: true,
            channels: 2,
            sample_rates: vec![48_000],
        }
    }

    #[kithara::test]
    #[case::unavailable(cpal::ErrorKind::DeviceNotAvailable)]
    fn named_device_disappearing_during_open_retries_default_once(#[case] kind: cpal::ErrorKind) {
        let requested =
            crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from("usb:lost".to_owned()));
        let mut route = crate::OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        let mut opened = Vec::new();
        let mut default_count = 0;
        let output = start_output(
            &mut route,
            [(crate::OutputDeviceId::from("usb:lost".to_owned()), "named")],
            || {
                default_count += 1;
                Some("default")
            },
            |device| {
                opened.push(device);
                if device == "named" {
                    Err(cpal::Error::new(kind).into())
                } else {
                    Ok((device, Some(default_info())))
                }
            },
        )
        .expect("default recovers the open-time disappearance");
        assert_eq!(output, "default");
        assert_eq!(opened, ["named", "default"]);
        assert_eq!(default_count, 1);
        assert_eq!(route.requested, requested);
        assert!(route.fell_back_to_default);
        assert_eq!(route.active, Some(default_info()));
        assert!(route.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:lost") && reason.contains("System Default")
        }));
    }

    #[kithara::test]
    fn named_device_invalidated_during_open_is_reopened_without_default() {
        let id = crate::OutputDeviceId::from("usb:present".to_owned());
        let requested = crate::OutputDeviceSelection::Named(id.clone());
        let mut route = crate::OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        let opened = std::cell::RefCell::new(Vec::new());
        let default_count = std::cell::Cell::new(0);
        let invalidated = std::cell::Cell::new(true);
        let start = |device: &'static str| -> Result<_, StartDeviceError> {
            opened.borrow_mut().push(device);
            if invalidated.replace(false) {
                Err(cpal::Error::new(cpal::ErrorKind::StreamInvalidated).into())
            } else {
                Ok((device, Some(default_info())))
            }
        };
        let default = || {
            default_count.set(default_count.get() + 1);
            Some("default")
        };
        let error = start_output(&mut route, [(id.clone(), "named")], default, start)
            .expect_err("an invalidated stream is neither a lost device nor opened");
        assert!(matches!(
            error,
            StartDeviceError::Cpal(ref error) if error.kind() == cpal::ErrorKind::StreamInvalidated
        ));
        assert!(StreamStartError::from(error).is_recoverable());
        assert_eq!(*opened.borrow(), ["named"]);
        assert_eq!(default_count.get(), 0);
        assert_eq!(route.requested, requested);
        assert!(!route.fell_back_to_default);
        assert!(route.active.is_none());

        let reopened = start_output(&mut route, [(id, "named")], default, start)
            .expect("the requested device reopens once its configuration settles");
        assert_eq!(reopened, "named");
        assert_eq!(*opened.borrow(), ["named", "named"]);
        assert_eq!(default_count.get(), 0);
        assert!(!route.fell_back_to_default);
        assert_eq!(route.active, Some(default_info()));
        assert!(route.reroute_reason.is_none());
    }

    #[kithara::test]
    #[case::unavailable(cpal::ErrorKind::DeviceNotAvailable)]
    fn named_device_disappearing_during_play_releases_processor_and_retries_default_once(
        #[case] kind: cpal::ErrorKind,
    ) {
        let requested =
            crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from("usb:lost".to_owned()));
        let mut route = crate::OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        let mut ctx = SessionGraph::new(firewheel::FirewheelConfig::default());
        let info = ActivateInfo {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            max_block_frames: NonZeroU32::new(512).expect("block"),
            num_stream_in_channels: 0,
            num_stream_out_channels: 2,
            input_to_output_latency_seconds: 0.0,
        };
        let mut attempts = Vec::new();
        let mut default_count = 0;
        let stream = start_output(
            &mut route,
            [(crate::OutputDeviceId::from("usb:lost".to_owned()), "named")],
            || {
                default_count += 1;
                Some("default")
            },
            |device| {
                attempts.push(device);
                let (install, incoming) = HeapRb::new(1).split();
                let processor = ctx
                    .activate(info)
                    .map_err(|error| StartDeviceError::Graph(error.to_string()))?;
                assert!(ctx.is_active());
                let started = crate::session::native_engine::cpal::start_with_play(
                    install,
                    incoming,
                    processor,
                    |_| {
                        if device == "named" {
                            Err(cpal::Error::new(kind))
                        } else {
                            Ok(())
                        }
                    },
                )?;
                Ok((started, Some(default_info())))
            },
        )
        .expect("default recovers a play-time device loss after processor release");
        assert!(ctx.is_active());
        assert_eq!(attempts, ["named", "default"]);
        assert_eq!(default_count, 1);
        assert_eq!(route.requested, requested);
        assert!(route.fell_back_to_default);
        assert_eq!(route.active, Some(default_info()));
        assert!(route.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:lost") && reason.contains("System Default")
        }));
        drop(stream);
    }

    #[kithara::test]
    fn named_device_invalidated_during_play_releases_processor_and_reopens_without_default() {
        let id = crate::OutputDeviceId::from("usb:present".to_owned());
        let requested = crate::OutputDeviceSelection::Named(id.clone());
        let mut route = crate::OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        let mut ctx = SessionGraph::new(firewheel::FirewheelConfig::default());
        let info = ActivateInfo {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            max_block_frames: NonZeroU32::new(512).expect("block"),
            num_stream_in_channels: 0,
            num_stream_out_channels: 2,
            input_to_output_latency_seconds: 0.0,
        };
        let mut attempts = Vec::new();
        let mut default_count = 0;
        let error = start_output(
            &mut route,
            [(id.clone(), "named")],
            || {
                default_count += 1;
                Some("default")
            },
            |device| {
                attempts.push(device);
                let (install, incoming) = HeapRb::new(1).split();
                let processor = ctx
                    .activate(info)
                    .map_err(|error| StartDeviceError::Graph(error.to_string()))?;
                let started = crate::session::native_engine::cpal::start_with_play(
                    install,
                    incoming,
                    processor,
                    |_| Err(cpal::Error::new(cpal::ErrorKind::StreamInvalidated)),
                )?;
                Ok((started, Some(default_info())))
            },
        )
        .err()
        .expect("an invalidated stream at play time is not a lost device");
        assert!(matches!(
            error,
            StartDeviceError::Cpal(ref error) if error.kind() == cpal::ErrorKind::StreamInvalidated
        ));
        assert!(StreamStartError::from(error).is_recoverable());
        assert_eq!(attempts, ["named"]);
        assert_eq!(default_count, 0);
        assert_eq!(route.requested, requested);
        assert!(!route.fell_back_to_default);

        let stream = start_output(
            &mut route,
            [(id, "named")],
            || {
                default_count += 1;
                Some("default")
            },
            |device| {
                attempts.push(device);
                let (install, incoming) = HeapRb::new(1).split();
                let processor = ctx
                    .activate(info)
                    .map_err(|error| StartDeviceError::Graph(error.to_string()))?;
                assert!(ctx.is_active());
                let started = crate::session::native_engine::cpal::start_with_play(
                    install,
                    incoming,
                    processor,
                    |_| Ok(()),
                )?;
                Ok((started, Some(default_info())))
            },
        )
        .expect("the requested device reopens once its configuration settles");
        assert!(ctx.is_active());
        assert_eq!(attempts, ["named", "named"]);
        assert_eq!(default_count, 0);
        assert!(!route.fell_back_to_default);
        assert!(route.reroute_reason.is_none());
        drop(stream);
    }

    #[kithara::test]
    fn a_failed_default_retry_keeps_metadata_empty_and_does_not_retry_again() {
        let id = crate::OutputDeviceId::from("usb:lost".to_owned());
        let mut route = crate::OutputDeviceSnapshot {
            requested: crate::OutputDeviceSelection::Named(id.clone()),
            active: Some(crate::OutputDeviceInfo {
                id: id.clone(),
                name: "USB DAC".into(),
                is_default: false,
                channels: 2,
                sample_rates: vec![48_000],
            }),
            ..Default::default()
        };
        let mut opened = Vec::new();
        let error = start_output(
            &mut route,
            [(id, "named")],
            || Some("default"),
            |device| {
                opened.push(device);
                Err::<((), _), _>(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable).into())
            },
        )
        .expect_err("neither route can open");
        assert_eq!(opened, ["named", "default"]);
        assert!(matches!(
            error,
            StartDeviceError::Cpal(error) if error.kind() == cpal::ErrorKind::DeviceNotAvailable
        ));
        assert!(route.active.is_none());
        assert!(!route.fell_back_to_default);
        assert!(route.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:lost") && !reason.contains("System Default")
        }));
    }

    #[kithara::test]
    fn a_pinned_route_reports_failed_discovery_instead_of_opening_default() {
        let requested = crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from(
            "usb:pinned".to_owned(),
        ));
        for (enumeration, reported) in [(true, "enumeration refused"), (false, "unreadable")] {
            let mut route = crate::OutputDeviceSnapshot {
                requested: requested.clone(),
                active: Some(default_info()),
                ..Default::default()
            };
            let mut default_count = 0;
            let error = start_discovered_output(
                &mut route,
                || {
                    if enumeration {
                        Err(cpal::Error::with_message(
                            cpal::ErrorKind::BackendError,
                            "enumeration refused",
                        ))
                    } else {
                        Ok(["usb:pinned"])
                    }
                },
                |_| {
                    if enumeration {
                        Ok("usb:pinned".to_owned())
                    } else {
                        Err(cpal::Error::with_message(
                            cpal::ErrorKind::BackendError,
                            "unreadable",
                        ))
                    }
                },
                || {
                    default_count += 1;
                    Some("default")
                },
                |_| -> Result<(&'static str, Option<crate::OutputDeviceInfo>), StartDeviceError> {
                    panic!("no device opens while discovery fails")
                },
            )
            .expect_err("a failed lookup is not a confirmed absence");
            assert_eq!(
                matches!(
                    error,
                    StartDeviceError::Discovery(DiscoveryError::Enumerate(_))
                ),
                enumeration
            );
            let error = StreamStartError::from(error);
            assert!(error.is_recoverable(), "{error}");
            assert!(error.to_string().contains(reported), "{error}");
            assert_eq!(default_count, 0, "{error}");
            assert_eq!(route.requested, requested);
            assert!(!route.fell_back_to_default, "{error}");
            assert!(route.reroute_reason.is_none(), "{error}");
            assert!(route.active.is_none(), "{error}");
        }
    }

    #[kithara::test]
    fn a_pinned_device_absent_from_a_complete_inventory_opens_default() {
        let requested = crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from(
            "usb:absent".to_owned(),
        ));
        let mut route = crate::OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        let mut default_count = 0;
        let opened = start_discovered_output(
            &mut route,
            || Ok(["usb:other", "system:default"]),
            |device| Ok((*device).to_owned()),
            || {
                default_count += 1;
                Some("default")
            },
            |device| Ok((device, Some(default_info()))),
        )
        .expect("a confirmed absence falls back");
        assert_eq!(opened, "default");
        assert_eq!(default_count, 1);
        assert_eq!(route.requested, requested);
        assert!(route.fell_back_to_default);
        assert!(route.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:absent") && reason.contains("System Default")
        }));
    }

    #[kithara::test]
    fn a_route_following_default_opens_it_without_an_inventory() {
        for route in [
            crate::OutputDeviceSnapshot::default(),
            crate::OutputDeviceSnapshot {
                requested: crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from(
                    "usb:gone".to_owned(),
                )),
                fell_back_to_default: true,
                ..Default::default()
            },
        ] {
            let mut route = route;
            let requested = route.requested.clone();
            let mut enumerated = false;
            let opened = start_discovered_output(
                &mut route,
                || -> Result<[&'static str; 1], cpal::Error> {
                    enumerated = true;
                    Err(cpal::Error::new(cpal::ErrorKind::BackendError))
                },
                |_| -> Result<String, cpal::Error> {
                    panic!("no identity is read for a route following default")
                },
                || Some("default"),
                |device| Ok((device, Some(default_info()))),
            )
            .expect("the default device needs no inventory");
            assert_eq!(opened, "default");
            assert!(!enumerated);
            assert_eq!(route.requested, requested);
        }
    }

    #[kithara::test]
    #[case::permissions(cpal::ErrorKind::PermissionDenied)]
    #[case::configuration(cpal::ErrorKind::UnsupportedConfig)]
    fn named_output_errors_other_than_disappearance_propagate_without_fallback(
        #[case] kind: cpal::ErrorKind,
    ) {
        let id = crate::OutputDeviceId::from("usb:present".to_owned());
        let mut route = crate::OutputDeviceSnapshot {
            requested: crate::OutputDeviceSelection::Named(id.clone()),
            ..Default::default()
        };
        let mut default_count = 0;
        let error = start_output(
            &mut route,
            [(id, ())],
            || {
                default_count += 1;
                Some(())
            },
            |_| Err::<((), _), _>(cpal::Error::new(kind).into()),
        )
        .expect_err("the typed error must propagate");
        assert!(matches!(
            &error,
            StartDeviceError::Cpal(cpal_error) if cpal_error.kind() == kind
        ));
        assert!(!StreamStartError::from(error).is_recoverable());
        assert_eq!(default_count, 0);
        assert!(!route.fell_back_to_default);
    }

    #[kithara::test]
    #[case::wideband(48_000, Some(16_000))]
    #[case::music(44_100, Some(16_000))]
    #[case::unspecified(48_000, None)]
    #[case::host_default(48_000, Some(44_100))]
    fn narrowband_default_recovers_music_rate(#[case] rate: u32, #[case] requested: Option<u32>) {
        let config = |rate| {
            cpal::SupportedStreamConfigRange::new(
                2,
                rate,
                rate,
                cpal::SupportedBufferSize::Unknown,
                cpal::SampleFormat::F32,
            )
        };
        let selected = select_format(
            config(16_000).with_max_sample_rate(),
            [config(rate)],
            requested,
            NonZeroU32::new(192_000).expect("nonzero ceiling"),
        )
        .expect("music format");
        assert_eq!(selected.sample_rate(), rate);
    }

    #[kithara::test]
    #[case::requested(95_000, 48_000, &[(48_000, 96_000)], Some(95_000))]
    #[case::default(95_000, 48_000, &[(48_000, 88_200)], Some(48_000))]
    #[case::bounded(95_000, 96_001, &[(44_100, 44_100), (96_000, 192_000)], Some(96_000))]
    #[case::above_maximum(95_000, 96_001, &[], None)]
    #[case::equally_close(95_000, 96_001, &[(44_100, 94_000), (96_000, 192_000)], Some(96_000))]
    #[case::equally_close_reversed(95_000, 96_001, &[(96_000, 192_000), (44_100, 94_000)], Some(96_000))]
    fn native_output_format_fits_the_session_maximum(
        #[case] requested: u32,
        #[case] default: u32,
        #[case] supported: &[(u32, u32)],
        #[case] expected: Option<u32>,
    ) {
        let config = |channels, format, min, max| {
            cpal::SupportedStreamConfigRange::new(
                channels,
                min,
                max,
                cpal::SupportedBufferSize::Unknown,
                format,
            )
        };
        let default = config(2, cpal::SampleFormat::F32, default, default).with_max_sample_rate();
        let configs = [
            config(1, cpal::SampleFormat::F32, requested, requested),
            config(2, cpal::SampleFormat::I16, requested, requested),
            config(2, cpal::SampleFormat::F32, 96_001, 96_001),
        ]
        .into_iter()
        .chain(
            supported
                .iter()
                .map(|&(min, max)| config(2, cpal::SampleFormat::F32, min, max)),
        );
        let maximum = NonZeroU32::new(96_000).expect("session maximum");
        let result = select_format(default, configs, Some(requested), maximum);

        if let Some(expected) = expected {
            let selected = result.expect("a compatible output format is available");
            assert_eq!(selected.sample_rate(), expected);
            assert_eq!(selected.channels(), default.channels());
            assert_eq!(selected.sample_format(), default.sample_format());
        } else {
            assert!(
                result.is_err(),
                "selected an out-of-bounds format: {result:?}"
            );
        }
    }
}
