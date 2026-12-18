//! Off-thread output identity, discovery, and route diagnostics.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

/// Output backend selected for a realtime `Host` session.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum RealtimeOutput {
    /// Platform audio output device. Native output requires the `backend-cpal` feature.
    #[default]
    Device,
    /// Device-free realtime pacer that pulls audio blocks on a steady clock and discards samples.
    Null,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RealtimeStreamConfig {
    pub(crate) output: RealtimeOutput,
    pub(crate) output_device: OutputDeviceSelection,
    pub(crate) output_block_frames: Option<NonZeroU32>,
}

/// Durable platform hardware identity, independent of the display name.
#[derive(
    Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize, derive_more::From, derive_more::AsRef,
)]
#[as_ref(str)]
#[serde(transparent)]
pub struct OutputDeviceId(String);

/// A physical output discovered on the session owner's thread.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputDeviceInfo {
    pub id: OutputDeviceId,
    pub name: String,
    pub is_default: bool,
    pub channels: u16,
    /// Supported rates owned by this long-lived, off-thread device snapshot.
    pub sample_rates: Vec<u32>,
}

/// Following the OS default differs from pinning its current hardware.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum OutputDeviceSelection {
    #[default]
    Default,
    Named(OutputDeviceId),
}

/// The requested selection and the route actually acquired by the owner.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OutputDeviceSnapshot {
    pub requested: OutputDeviceSelection,
    pub active: Option<OutputDeviceInfo>,
    pub fell_back_to_default: bool,
    pub reroute_reason: Option<String>,
}

#[cfg(any(test, all(feature = "backend-cpal", not(target_arch = "wasm32"))))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolvedOutput<T> {
    Selected(T),
    Fallback(T),
}

impl OutputDeviceSnapshot {
    #[cfg(any(test, all(feature = "backend-cpal", not(target_arch = "wasm32"))))]
    pub(crate) fn resolve<T>(
        &mut self,
        devices: impl IntoIterator<Item = (OutputDeviceId, T)>,
        default: impl FnOnce() -> Option<T>,
    ) -> Option<ResolvedOutput<T>> {
        if let OutputDeviceSelection::Named(id) = &self.requested {
            if !self.fell_back_to_default
                && let Some((_, device)) = devices.into_iter().find(|(uid, _)| uid == id)
            {
                return Some(ResolvedOutput::Selected(device));
            }
            return default().map_or_else(
                || {
                    self.unavailable();
                    None
                },
                |device| Some(ResolvedOutput::Fallback(device)),
            );
        }
        default().map_or_else(
            || {
                self.unavailable();
                None
            },
            |device| Some(ResolvedOutput::Selected(device)),
        )
    }

    pub(crate) fn unavailable(&mut self) {
        self.fell_back_to_default = false;
        self.reroute_reason = Some(match &self.requested {
            OutputDeviceSelection::Named(id) => {
                format!("Audio output {} is unavailable", id.as_ref())
            }
            OutputDeviceSelection::Default => "Audio output is unavailable".to_owned(),
        });
        self.active = None;
    }

    pub(crate) fn commit_fallback(&mut self) {
        if let OutputDeviceSelection::Named(id) = &self.requested {
            self.fell_back_to_default = true;
            self.reroute_reason = Some(format!(
                "Audio output {} is unavailable; using System Default",
                id.as_ref()
            ));
        }
    }
}

/// Enumerates native physical outputs off the audio thread.
#[must_use]
pub fn output_devices() -> Vec<OutputDeviceInfo> {
    #[cfg(all(feature = "backend-cpal", not(target_arch = "wasm32")))]
    {
        native::devices()
    }
    #[cfg(not(all(feature = "backend-cpal", not(target_arch = "wasm32"))))]
    {
        Vec::new()
    }
}

#[cfg(all(feature = "backend-cpal", not(target_arch = "wasm32")))]
pub(crate) mod native {
    use firewheel::cpal::cpal::{
        self,
        traits::{DeviceTrait, HostTrait},
    };

    use super::{OutputDeviceId, OutputDeviceInfo};

    pub(crate) fn info(
        device: &cpal::Device,
        default: Option<&cpal::DeviceId>,
    ) -> Option<OutputDeviceInfo> {
        let id = device.id().ok()?;
        let config = device.default_output_config().ok()?;
        let sample_rates = device.supported_output_configs().ok()?.flat_map(|range| {
            [range.min_sample_rate(), range.max_sample_rate()]
                .into_iter()
                .chain(
                    [44_100, 48_000, 88_200, 96_000, 176_400, 192_000]
                        .into_iter()
                        .filter(move |rate| {
                            (range.min_sample_rate()..=range.max_sample_rate()).contains(rate)
                        }),
                )
        });
        let mut info = OutputDeviceInfo {
            is_default: default == Some(&id),
            id: OutputDeviceId::from(id.to_string()),
            name: device.description().ok()?.name().to_owned(),
            channels: config.channels(),
            sample_rates: sample_rates.collect(),
        };
        info.sample_rates.sort_unstable();
        info.sample_rates.dedup();
        Some(info)
    }

    pub(crate) fn devices() -> Vec<OutputDeviceInfo> {
        let host = cpal::default_host();
        let default = host
            .default_output_device()
            .and_then(|device| device.id().ok());
        host.output_devices().map_or_else(
            |_| Vec::new(),
            |devices| {
                devices
                    .filter_map(|device| info(&device, default.as_ref()))
                    .collect()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn hardware_identity_disambiguates_names_and_default_is_not_a_pin() {
        let devices = || {
            [
                (OutputDeviceId::from("uid:1".to_owned()), ("USB DAC", 1)),
                (OutputDeviceId::from("uid:2".to_owned()), ("USB DAC", 2)),
            ]
        };
        let mut route = OutputDeviceSnapshot::default();
        assert_eq!(
            route.resolve(devices(), || Some(("OS default", 0))),
            Some(ResolvedOutput::Selected(("OS default", 0)))
        );
        route.requested = OutputDeviceSelection::Named(OutputDeviceId::from("uid:2".to_owned()));
        let resolved = route.resolve(devices(), || None);
        assert_eq!(resolved, Some(ResolvedOutput::Selected(("USB DAC", 2))));
        assert!(!route.fell_back_to_default);
        route.requested = OutputDeviceSelection::Named(OutputDeviceId::from("missing".to_owned()));
        assert_eq!(
            route.resolve(devices(), || Some(("OS default", 0))),
            Some(ResolvedOutput::Fallback(("OS default", 0)))
        );
        assert!(!route.fell_back_to_default);
        assert!(route.reroute_reason.is_none());
        route.commit_fallback();
        assert!(route.fell_back_to_default);
        assert!(
            route.reroute_reason.as_deref().is_some_and(
                |reason| reason.contains("missing") && reason.contains("System Default")
            )
        );
    }

    #[kithara::test]
    fn missing_route_preserves_requested_uid_and_commits_fallback_after_startup() {
        let requested = OutputDeviceSelection::Named(OutputDeviceId::from("usb:42".to_owned()));
        let mut snapshot = OutputDeviceSnapshot {
            requested: requested.clone(),
            ..Default::default()
        };
        snapshot.unavailable();
        assert_eq!(snapshot.requested, requested);
        assert!(!snapshot.fell_back_to_default);
        assert!(snapshot.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:42") && !reason.contains("System Default")
        }));
        snapshot.commit_fallback();
        assert!(snapshot.fell_back_to_default);
        assert!(snapshot.reroute_reason.as_deref().is_some_and(|reason| {
            reason.contains("usb:42") && reason.contains("System Default")
        }));
    }

    #[kithara::test]
    fn settings_remain_copy_and_default_selection_follows_the_os() {
        fn is_copy<T: Copy>() {}
        is_copy::<crate::HostSettings>();
        assert_eq!(
            OutputDeviceSelection::default(),
            OutputDeviceSelection::Default
        );
    }
}
